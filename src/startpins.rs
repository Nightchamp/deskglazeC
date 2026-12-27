//! 读取 Windows 10 / 11 原开始菜单已固定的应用，并做磁盘缓存与增量刷新。
//! 优先通过系统官方的 Export-StartLayout 在后台导出（Win11 为 JSON，Win10 为 XML），
//! 避免依赖未公开的加密二进制细节；同时用 start2.bin 修改时间做命中校验，未变化时不重复启动子进程。
use crate::config::dir;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::Mutex;
use std::time::{Duration, Instant, UNIX_EPOCH};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

/// 从开始菜单导出文件里解析出的原始条目
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RawPin {
    /// 打包应用或桌面应用 AUMID（对应 shell:AppsFolder\<id>）
    AppId(String),
    /// 桌面快捷方式（.lnk）或程序路径（可能带 %ALLUSERSPROFILE% 等环境变量）
    Link(String),
}

/// 解析完成、可直接展示和匹配的应用固定项
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StartPin {
    pub name: String,
    /// shell:AppsFolder\<AUMID> 或展开后的本地路径
    pub target: String,
    /// 可选的 AUMID，用于精确匹配 AppsFolder 里的条目
    pub aumid: String,
    /// 可选的小写程序主名（不含扩展名）
    pub exe: String,
}

#[derive(Default)]
struct State {
    pins: Vec<StartPin>,
    stamp: String,
    cache_read: bool,
    ready: bool,
    failed: bool,
    last_refresh: Option<Instant>,
}

static STATE: Mutex<State> = Mutex::new(State {
    pins: Vec::new(),
    stamp: String::new(),
    cache_read: false,
    ready: false,
    failed: false,
    last_refresh: None,
});
static REFRESHING: AtomicBool = AtomicBool::new(false);

fn cache_file() -> PathBuf { dir().join("startpins.txt") }

/// Windows 11 开始菜单布局文件的修改戳（mtime_secs:size），Win10 或文件不存在时返回 None
fn start_bin_stamp() -> Option<String> {
    let base = PathBuf::from(std::env::var_os("LOCALAPPDATA")?)
        .join("Packages\\Microsoft.Windows.StartMenuExperienceHost_cw5n1h2txyewy\\LocalState");
    for name in ["start2.bin", "start.bin"] {
        let p = base.join(name);
        if let Ok(m) = std::fs::metadata(&p) {
            if let Some(ns) = m.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_nanos()) {
                return Some(format!("{name}:{ns}:{}", m.len()));
            }
        }
    }
    None
}

fn clean_field(s: &str) -> String { s.replace(['|', '\r', '\n'], " ").trim().to_string() }

pub fn parse_cache(s: &str) -> Option<(String, Vec<StartPin>)> {
    let mut lines = s.lines();
    let head = lines.next()?.trim();
    let stamp = head.strip_prefix("v2|")?.to_string();
    let mut pins = vec![];
    for l in lines {
        if l.trim().is_empty() { continue; }
        let mut p = l.splitn(4, '|');
        let (Some(name), Some(target)) = (p.next(), p.next()) else { continue };
        let target = target.trim();
        if target.is_empty() { continue; }
        pins.push(StartPin {
            name: name.trim().into(),
            target: target.into(),
            aumid: p.next().unwrap_or("").trim().into(),
            exe: p.next().unwrap_or("").trim().to_lowercase(),
        });
    }
    Some((stamp, pins))
}

pub fn format_cache(stamp: &str, pins: &[StartPin]) -> String {
    let mut out = format!("v2|{}\n", clean_field(stamp));
    for p in pins {
        out.push_str(&format!(
            "{}|{}|{}|{}\n",
            clean_field(&p.name),
            clean_field(&p.target),
            clean_field(&p.aumid),
            clean_field(&p.exe),
        ));
    }
    out
}

fn ensure_cached() {
    let mut st = STATE.lock().unwrap();
    if st.cache_read { return; }
    st.cache_read = true;
    if let Ok(text) = std::fs::read_to_string(cache_file()) {
        if let Some((stamp, pins)) = parse_cache(&text) {
            st.stamp = stamp;
            st.pins = pins;
            st.ready = true;
        }
    }
}

impl State {
    fn should_refresh(&self, stamp: Option<&str>, force: bool) -> bool {
        if force { return true; }
        // 导出失败不更新成功戳，也不覆盖上次成功的缓存；短暂退避后仍可重试。
        if self.failed {
            return self.last_refresh.is_none_or(|t| t.elapsed() >= Duration::from_secs(15));
        }
        if let Some(stamp) = stamp {
            !self.ready || self.stamp != stamp
        } else {
            self.last_refresh.is_none_or(|t| t.elapsed() >= Duration::from_secs(60))
        }
    }

    fn finish(&mut self, stamp: &str, result: Option<(&[StartPin], bool)>) -> bool {
        let was_failed = self.failed;
        self.last_refresh = Some(Instant::now());
        self.failed = !result.is_some_and(|(_, complete)| complete);
        if let Some((pins, true)) = result {
            let changed = !self.ready || was_failed || self.pins != pins;
            self.pins = pins.to_vec();
            self.stamp = stamp.into();
            self.ready = true;
            changed
        } else {
            // 失败（包括部分条目无法解析）不覆盖最近一次完整成功的内容和戳。
            // 首次读取无旧缓存时，可展示已解析的临时列表，但仍会重试，也不会写磁盘。
            let mut changed = !was_failed || !self.ready;
            if !self.ready {
                if let Some((pins, false)) = result {
                    changed |= self.pins != pins;
                    self.pins = pins.to_vec();
                }
            }
            changed
        }
    }
}

/// 当前已知的系统开始菜单固定项（立即返回，不阻塞界面线程）
pub fn list() -> Vec<StartPin> {
    ensure_cached();
    STATE.lock().unwrap().pins.clone()
}

/// 是否仍在首次加载（缓存为空且后台读取尚未完成）
pub fn loading() -> bool {
    ensure_cached();
    let st = STATE.lock().unwrap();
    !st.ready && REFRESHING.load(SeqCst)
}

/// 导出未成功，不能当作「没有固定项」。
pub fn failed() -> bool {
    STATE.lock().unwrap().failed
}

/// 根据目标路径反查开始菜单固定项的显示名称（右键菜单用）
pub fn name_of(target: &str) -> Option<String> {
    ensure_cached();
    let st = STATE.lock().unwrap();
    st.pins.iter().find(|p| p.target.eq_ignore_ascii_case(target)).map(|p| p.name.clone()).filter(|s| !s.is_empty())
}

/// 按需在后台刷新系统开始菜单固定项；Win11 下若 start2.bin 未变且已有缓存则跳过子进程
pub fn refresh(ui: HWND, force: bool) {
    ensure_cached();
    let cur_stamp = start_bin_stamp();
    if !STATE.lock().unwrap().should_refresh(cur_stamp.as_deref(), force) { return; }
    if REFRESHING.swap(true, SeqCst) { return; }
    let ui = ui.0 as isize;
    let spawn = std::thread::Builder::new().stack_size(256 * 1024).spawn(move || {
        struct Guard;
        impl Drop for Guard {
            fn drop(&mut self) { REFRESHING.store(false, SeqCst); }
        }
        let _guard = Guard;
        let stamp = start_bin_stamp().unwrap_or_else(|| "0".into());
        let pins = export_raw_pins().map(|raw| resolve_all(&raw));
        let changed = STATE.lock().unwrap().finish(&stamp, pins.as_ref().map(|(v, complete)| (v.as_slice(), *complete)));
        if let Some((pins, true)) = pins {
            let tmp = dir().join("startpins.tmp");
            let _ = std::fs::create_dir_all(dir());
            if std::fs::write(&tmp, format_cache(&stamp, &pins)).is_ok() {
                let _ = std::fs::rename(&tmp, cache_file());
            }
        }
        // 确保界面收到消息时 loading() 已不再为真。
        drop(_guard);
        if changed && ui != 0 {
            unsafe { let _ = PostMessageW(Some(HWND(ui as _)), crate::WM_NOTE, WPARAM(crate::NOTE_START_PINS), LPARAM(0)); }
        }
    });
    if spawn.is_err() {
        STATE.lock().unwrap().finish("", None);
        REFRESHING.store(false, SeqCst);
    }
}

/// 解析 Windows 11 Export-StartLayout 导出的 JSON
pub fn parse_win11_json(text: &str) -> Option<Vec<RawPin>> {
    let text = text.trim_start_matches('\u{feff}');
    let v = serde_json::from_str::<serde_json::Value>(text).ok()?;
    let mut out = vec![];
    let mut seen = HashSet::new();
    fn push(out: &mut Vec<RawPin>, seen: &mut HashSet<String>, pin: RawPin) {
        let key = match &pin {
            RawPin::AppId(s) => format!("id:{}", s.trim().to_lowercase()),
            RawPin::Link(s) => format!("lnk:{}", s.trim().to_lowercase()),
        };
        if seen.insert(key) { out.push(pin); }
    }
    fn walk(val: &serde_json::Value, out: &mut Vec<RawPin>, seen: &mut HashSet<String>) {
        match val {
            serde_json::Value::Array(arr) => {
                for item in arr { walk(item, out, seen); }
            }
            serde_json::Value::Object(map) => {
                for key in ["packagedAppId", "desktopAppId"] {
                    if let Some(s) = map.get(key).and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
                        push(out, seen, RawPin::AppId(s.into()));
                        return;
                    }
                }
                if let Some(s) = map.get("desktopAppLink").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
                    push(out, seen, RawPin::Link(s.into()));
                    return;
                }
                // 兼容可能存在的文件夹嵌套结构
                for key in ["pinnedList", "items", "children", "primaryOEMPins"] {
                    if let Some(sub) = map.get(key) { walk(sub, out, seen); }
                }
            }
            _ => {}
        }
    }
    let list = v.get("pinnedList").or_else(|| v.get("primaryOEMPins")).unwrap_or(&v);
    let entries = list.as_array()?;
    walk(list, &mut out, &mut seen);
    // 未识别的非空布局不是成功导出的空菜单。
    (entries.is_empty() || !out.is_empty()).then_some(out)
}

fn xml_unescape(s: &str) -> String {
    if !s.contains('&') { return s.into(); }
    s.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
}

fn xml_attr(tag: &str, name: &str) -> Option<String> {
    let bytes = tag.as_bytes();
    let nlen = name.len();
    let mut i = 0;
    while i + nlen < bytes.len() {
        // 属性名前必须是空白字符，避免把 SecondaryTile 的属性名局部误命中
        let boundary = i == 0 || bytes[i - 1].is_ascii_whitespace();
        if boundary && tag[i..].get(..nlen).is_some_and(|s| s.eq_ignore_ascii_case(name)) {
            let mut j = i + nlen;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() { j += 1; }
            if j < bytes.len() && bytes[j] == b'=' {
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() { j += 1; }
                if let Some(&q) = bytes.get(j).filter(|&&b| b == b'"' || b == b'\'') {
                    let start = j + 1;
                    if let Some(end) = bytes[start..].iter().position(|&b| b == q) {
                        let raw = &tag[start..start + end];
                        let val = xml_unescape(raw).trim().to_string();
                        if !val.is_empty() { return Some(val); }
                    }
                }
            }
        }
        i += 1;
    }
    None
}

/// 解析 Windows 10 Export-StartLayout 导出的 XML
pub fn parse_win10_xml(text: &str) -> Option<Vec<RawPin>> {
    let text = text.trim_start_matches('\u{feff}').trim();
    // 只接受完整的 Export-StartLayout 布局，而非空文本、错误页面或截断的导出。
    if !text.contains("<LayoutModificationTemplate") || !text.ends_with("</LayoutModificationTemplate>") {
        return None;
    }
    let mut out = vec![];
    let mut seen = HashSet::new();
    let mut rest = text;
    let mut stack: Vec<&str> = vec![];
    while let Some(lt) = rest.find('<') {
        rest = &rest[lt + 1..];
        let gt = rest.find('>')?;
        let tag = &rest[..gt];
        rest = &rest[gt + 1..];
        let trimmed = tag.trim_start();
        if trimmed.starts_with('!') || trimmed.starts_with('?') { continue; }
        if let Some(end) = trimmed.strip_prefix('/') {
            if stack.pop()? != end.trim() { return None; }
            continue;
        }
        let name_end = trimmed.find(|c: char| c.is_ascii_whitespace() || c == '/').unwrap_or(trimmed.len());
        let raw_name = &trimmed[..name_end];
        if !trimmed.ends_with('/') { stack.push(raw_name); }
        let local = raw_name.rsplit(':').next().unwrap_or(raw_name);
        if !local.eq_ignore_ascii_case("Tile") && !local.eq_ignore_ascii_case("DesktopApplicationTile") {
            continue;
        }
        let pin = if let Some(id) = xml_attr(trimmed, "AppUserModelID") {
            Some(RawPin::AppId(id))
        } else if let Some(id) = xml_attr(trimmed, "DesktopApplicationID") {
            Some(RawPin::AppId(id))
        } else {
            xml_attr(trimmed, "DesktopApplicationLinkPath").map(RawPin::Link)
        };
        if let Some(pin) = pin {
            let key = match &pin {
                RawPin::AppId(s) => format!("id:{}", s.to_lowercase()),
                RawPin::Link(s) => format!("lnk:{}", s.to_lowercase()),
            };
            if seen.insert(key) { out.push(pin); }
        }
    }
    stack.is_empty().then_some(out)
}

fn run_export(ext: &str, use_app_id: bool) -> Option<String> {
    use std::os::windows::process::CommandExt;
    let _ = std::fs::create_dir_all(dir());
    let tmp = dir().join(format!("startlayout_{}.{ext}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    struct Clean(PathBuf);
    impl Drop for Clean {
        fn drop(&mut self) { let _ = std::fs::remove_file(&self.0); }
    }
    let _clean = Clean(tmp.clone());
    let script = if use_app_id {
        "Export-StartLayout -UseDesktopApplicationID -Path $env:DG_OUT"
    } else {
        "Export-StartLayout -Path $env:DG_OUT"
    };
    let powershell = PathBuf::from(std::env::var_os("SystemRoot")?)
        .join("System32\\WindowsPowerShell\\v1.0\\powershell.exe");
    let mut child = Command::new(powershell)
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("DG_OUT", &tmp)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(0x0800_0000)
        .spawn()
        .ok()?;
    let began = Instant::now();
    let status = loop {
        if let Ok(Some(status)) = child.try_wait() { break status; }
        if began.elapsed() >= Duration::from_secs(20) {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    if !status.success() { return None; }
    std::fs::read_to_string(&tmp).ok().filter(|s| !s.trim().is_empty())
}

fn legacy_startmenu_pins() -> Vec<RawPin> {
    let mut out = vec![];
    let Some(app) = std::env::var_os("APPDATA") else { return out };
    let d = PathBuf::from(app).join("Microsoft\\Internet Explorer\\Quick Launch\\User Pinned\\StartMenu");
    for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
        let p = e.path();
        if p.extension().is_some_and(|x| x.eq_ignore_ascii_case("lnk")) {
            out.push(RawPin::Link(p.to_string_lossy().into()));
        }
    }
    out
}

fn export_raw_pins() -> Option<Vec<RawPin>> {
    if crate::sys::win10() {
        run_export("xml", false).and_then(|s| parse_win10_xml(&s))
            .or_else(|| run_export("xml", true).and_then(|s| parse_win10_xml(&s)))
            .or_else(|| {
                let legacy = legacy_startmenu_pins();
                (!legacy.is_empty()).then_some(legacy)
            })
    } else {
        run_export("json", false).and_then(|s| parse_win11_json(&s))
            .or_else(|| run_export("xml", false).and_then(|s| parse_win10_xml(&s)))
    }
}

fn file_stem(p: &str) -> String {
    let f = p.trim_end_matches(['\\', '/']).rsplit(['\\', '/']).next().unwrap_or(p);
    f.rsplit_once('.').map(|x| x.0).unwrap_or(f).to_string()
}

fn exe_stem(p: &str) -> String {
    if p.to_ascii_lowercase().ends_with(".exe") { file_stem(p).to_lowercase() } else { String::new() }
}

fn fallback_id_name(id: &str) -> String {
    let base = id.split('!').next().unwrap_or(id);
    let base = base.split('_').next().unwrap_or(base);
    let tail = base.rsplit(['\\', '.']).next().unwrap_or(base);
    file_stem(tail)
}

fn resolve_all(raw: &[RawPin]) -> (Vec<StartPin>, bool) {
    let com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok();
    let mut complete = true;
    let mut out = vec![];
    let mut seen = HashSet::new();
    for item in raw {
        let resolved = match item {
            RawPin::AppId(id) => {
                let norm = id.replace('/', "\\");
                let target = format!("{}{norm}", crate::launcher::PREFIX);
                let name = crate::tasks::display_name(&target)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| fallback_id_name(&norm));
                let exe = crate::tasks::aumid_exe(&norm).map(|p| exe_stem(&p)).unwrap_or_default();
                Some(StartPin { name, target, aumid: norm, exe })
            }
            RawPin::Link(raw_path) => {
                let expanded = crate::tasks::env_path(raw_path);
                if expanded.is_empty() || !Path::new(&expanded).exists() {
                    None
                } else {
                    let (exe_path, aumid) = if expanded.to_ascii_lowercase().ends_with(".lnk") {
                        crate::tasks::resolve_link(&expanded).unwrap_or_default()
                    } else {
                        (expanded.clone(), String::new())
                    };
                    let exe = exe_stem(&exe_path);
                    let name = crate::tasks::display_name(&expanded)
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| file_stem(&expanded));
                    Some(StartPin { name, target: expanded, aumid, exe })
                }
            }
        };
        if let Some(pin) = resolved {
            // AUMID/EXE 不足以识别快捷方式的启动行为（参数、工作目录等）。
            let key = pin.target.to_lowercase();
            if seen.insert(key) {
                out.push(pin);
            }
        } else {
            complete = false;
        }
    }
    if com { unsafe { CoUninitialize(); } }
    (out, complete)
}

/// 在 AppsFolder 全量列表中为系统开始菜单固定项寻找最匹配条目
pub fn match_app<'a>(pin: &StartPin, all: &'a [crate::launcher::Item]) -> Option<&'a crate::launcher::Item> {
    // 只能复用相同的启动入口，不能以 EXE、显示名或快捷方式的 AUMID 替换原入口。
    all.iter().find(|i| i.target.eq_ignore_ascii_case(&pin.target))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_win11_json_layout() {
        let json = "\u{feff}{\"pinnedList\":[
            {\"packagedAppId\":\"Microsoft.WindowsStore_8wekyb3d8bbwe!App\"},
            {\"desktopAppLink\":\"%ALLUSERSPROFILE%\\\\Microsoft\\\\Windows\\\\Start Menu\\\\Programs\\\\Microsoft Edge.lnk\"},
            {\"desktopAppId\":\"Microsoft.Windows.Explorer\"},
            {\"packagedAppId\":\"microsoft.windowsstore_8wekyb3d8bbwe!app\"},
            {\"secondaryTile\":{\"tileId\":\"x\",\"displayName\":\"Web\"}},
            {\"items\":[{\"packagedAppId\":\"Microsoft.WindowsCalculator_8wekyb3d8bbwe!App\"}]}
        ]}";
        assert_eq!(
            parse_win11_json(json).unwrap(),
            vec![
                RawPin::AppId("Microsoft.WindowsStore_8wekyb3d8bbwe!App".into()),
                RawPin::Link("%ALLUSERSPROFILE%\\Microsoft\\Windows\\Start Menu\\Programs\\Microsoft Edge.lnk".into()),
                RawPin::AppId("Microsoft.Windows.Explorer".into()),
                RawPin::AppId("Microsoft.WindowsCalculator_8wekyb3d8bbwe!App".into()),
            ]
        );
    }

    #[test]
    fn parses_win10_xml_layout() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
        <LayoutModificationTemplate xmlns:start="http://schemas.microsoft.com/Start/2014/StartLayout">
          <DefaultLayoutOverride>
            <StartLayoutCollection>
              <start:Group Name="Main">
                <start:Tile Size="2x2" Column="0" Row="0" AppUserModelID="Microsoft.WindowsCalculator_8wekyb3d8bbwe!App" />
                <start:DesktopApplicationTile Size="2x2" Column="2" Row="0" DesktopApplicationID="Microsoft.Windows.Explorer" />
                <start:DesktopApplicationTile Size="2x2" Column="4" Row="0" DesktopApplicationLinkPath="%ALLUSERSPROFILE%\Start Menu\R&amp;D\Code.lnk" />
                <start:SecondaryTile Size="2x2" AppUserModelID="Ignored.Secondary!App" />
                <start:Tile Size="2x2" Column="0" Row="2" AppUserModelID="microsoft.windowscalculator_8wekyb3d8bbwe!app" />
              </start:Group>
            </StartLayoutCollection>
          </DefaultLayoutOverride>
        </LayoutModificationTemplate>"#;
        assert_eq!(
            parse_win10_xml(xml).unwrap(),
            vec![
                RawPin::AppId("Microsoft.WindowsCalculator_8wekyb3d8bbwe!App".into()),
                RawPin::AppId("Microsoft.Windows.Explorer".into()),
                RawPin::Link("%ALLUSERSPROFILE%\\Start Menu\\R&D\\Code.lnk".into()),
            ]
        );
    }

    #[test]
    fn cache_round_trips() {
        let pins = vec![
            StartPin { name: "Edge".into(), target: "shell:AppsFolder\\MSEdge".into(), aumid: "MSEdge".into(), exe: "msedge".into() },
            StartPin { name: "A | B".into(), target: "C:\\a\\b.lnk".into(), aumid: String::new(), exe: "b".into() },
        ];
        let text = format_cache("start2.bin:123:456", &pins);
        let (stamp, parsed) = parse_cache(&text).unwrap();
        assert_eq!(stamp, "start2.bin:123:456");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0], pins[0]);
        assert_eq!(parsed[1].name, "A   B");
        assert_eq!(parsed[1].target, "C:\\a\\b.lnk");
    }

    #[test]
    fn match_app_only_reuses_identical_launch_target() {
        let all = vec![
            crate::launcher::Item::new("Microsoft Edge", "MSEdge", "C:\\Program Files\\Edge\\msedge.exe", ""),
            crate::launcher::Item::new("计算器", "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App", "", ""),
        ];
        let p_uwp = StartPin { name: "Calculator".into(), target: "shell:AppsFolder\\Microsoft.WindowsCalculator_8wekyb3d8bbwe!App".into(), aumid: "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App".into(), exe: String::new() };
        assert_eq!(match_app(&p_uwp, &all).map(|i| i.name.as_str()), Some("计算器"));

        let p_lnk = StartPin { name: "Edge".into(), target: "C:\\ProgramData\\...\\Microsoft Edge.lnk".into(), aumid: "MSEdge".into(), exe: "msedge".into() };
        assert!(match_app(&p_lnk, &all).is_none());

        let p_exe = StartPin { name: "Edge".into(), target: "C:\\edge.lnk".into(), aumid: String::new(), exe: "msedge".into() };
        assert!(match_app(&p_exe, &all).is_none());
    }
    #[test]
    fn empty_layout_is_distinct_from_failed_export() {
        assert_eq!(parse_win11_json(r#"{"pinnedList":[]}"#), Some(vec![]));
        assert_eq!(parse_win11_json("{}"), None);
        assert_eq!(parse_win11_json(r#"{"pinnedList":[{"unknown":"value"}]}"#), None);
        assert_eq!(parse_win11_json("broken JSON"), None);
        assert_eq!(parse_win10_xml("<LayoutModificationTemplate></LayoutModificationTemplate>"), Some(vec![]));
        assert_eq!(parse_win10_xml("<LayoutModificationTemplate><a></LayoutModificationTemplate>"), None);
        assert_eq!(parse_win10_xml(""), None);
        // 旧版曾把失败当成空菜单持久化；不能再读作成功缓存。
        assert!(parse_cache("v1|start2.bin:123:456\n").is_none());
    }

    #[test]
    fn failed_refresh_preserves_cache_and_retries_same_stamp() {
        let mut st = State::default();
        let pins = [StartPin { name: "Browser".into(), target: "browser.exe".into(), ..Default::default() }];
        assert!(st.finish("old", Some((&pins, true))));
        assert!(!st.should_refresh(Some("old"), false));
        assert!(st.finish("new", None));
        assert_eq!(st.stamp, "old");
        assert_eq!(st.pins, pins);
        assert!(!st.should_refresh(Some("new"), false));
        st.last_refresh = Some(Instant::now() - Duration::from_secs(16));
        assert!(st.should_refresh(Some("new"), false));
        assert!(st.finish("new", Some((&[], true))));
        assert!(st.pins.is_empty());
        assert!(!st.failed);
        assert!(!st.should_refresh(Some("new"), false));
    }

    #[test]
    fn partial_refresh_keeps_existing_cache_or_shows_provisional_pins() {
        let mut st = State::default();
        let pins = [StartPin { target: "one.lnk".into(), ..Default::default() }];
        assert!(st.finish("partial", Some((&pins, false))));
        assert!(!st.ready && st.failed);
        assert_eq!(st.pins, pins);
        assert!(st.stamp.is_empty());
        let complete = [pins[0].clone(), StartPin { target: "two.lnk".into(), ..Default::default() }];
        assert!(st.finish("complete", Some((&complete, true))));
        assert!(st.finish("partial-again", Some((&pins, false))));
        assert_eq!(st.stamp, "complete");
        assert_eq!(st.pins, complete);
        st.last_refresh = Some(Instant::now() - Duration::from_secs(16));
        assert!(st.should_refresh(Some("partial-again"), false));
    }

}
