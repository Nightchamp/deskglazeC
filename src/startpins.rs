//! 读取 Windows 10 / 11 原开始菜单已固定的应用，并做磁盘缓存与增量刷新。
//! 优先通过系统官方的 Export-StartLayout 在后台导出（Win11 为 JSON，Win10 为 XML），
//! 避免依赖未公开的加密二进制细节；同时用 start2.bin 修改时间做命中校验，未变化时不重复启动子进程。
use crate::config::dir;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::Mutex;
use std::time::{Instant, UNIX_EPOCH};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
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
    last_refresh: Option<Instant>,
}

static STATE: Mutex<State> = Mutex::new(State {
    pins: Vec::new(),
    stamp: String::new(),
    cache_read: false,
    ready: false,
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
            let secs = m.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
            return Some(format!("{name}:{secs}:{}", m.len()));
        }
    }
    None
}

fn clean_field(s: &str) -> String { s.replace(['|', '\r', '\n'], " ").trim().to_string() }

pub fn parse_cache(s: &str) -> Option<(String, Vec<StartPin>)> {
    let mut lines = s.lines();
    let head = lines.next()?.trim();
    let stamp = head.strip_prefix("v1|")?.to_string();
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
    let mut out = format!("v1|{}\n", clean_field(stamp));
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
    {
        let st = STATE.lock().unwrap();
        if !force {
            if let Some(ref s) = cur_stamp {
                if st.ready && st.stamp == *s { return; }
            } else if st.last_refresh.is_some_and(|t| t.elapsed().as_secs() < 60) {
                return;
            }
        }
    }
    if REFRESHING.swap(true, SeqCst) { return; }
    let ui = ui.0 as isize;
    let spawn = std::thread::Builder::new().stack_size(256 * 1024).spawn(move || {
        struct Guard;
        impl Drop for Guard {
            fn drop(&mut self) { REFRESHING.store(false, SeqCst); }
        }
        let _guard = Guard;
        let stamp = start_bin_stamp().unwrap_or_else(|| "0".into());
        let raw = export_raw_pins();
        let pins = resolve_all(&raw);
        let changed = {
            let mut st = STATE.lock().unwrap();
            let diff = st.pins != pins || !st.ready;
            st.pins = pins.clone();
            st.stamp = stamp.clone();
            st.ready = true;
            st.last_refresh = Some(Instant::now());
            diff
        };
        let tmp = dir().join("startpins.tmp");
        let _ = std::fs::create_dir_all(dir());
        if std::fs::write(&tmp, format_cache(&stamp, &pins)).is_ok() {
            let _ = std::fs::rename(&tmp, cache_file());
        }
        if changed && ui != 0 {
            unsafe { let _ = PostMessageW(Some(HWND(ui as _)), crate::WM_NOTE, WPARAM(crate::NOTE_START_PINS), LPARAM(0)); }
        }
    });
    if spawn.is_err() {
        REFRESHING.store(false, SeqCst);
    }
}

/// 解析 Windows 11 Export-StartLayout 导出的 JSON
pub fn parse_win11_json(text: &str) -> Vec<RawPin> {
    let text = text.trim_start_matches('\u{feff}');
    let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else { return vec![] };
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
    if let Some(list) = v.get("pinnedList") {
        walk(list, &mut out, &mut seen);
    } else {
        walk(&v, &mut out, &mut seen);
    }
    out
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
pub fn parse_win10_xml(text: &str) -> Vec<RawPin> {
    let text = text.trim_start_matches('\u{feff}');
    let mut out = vec![];
    let mut seen = HashSet::new();
    let mut rest = text;
    while let Some(lt) = rest.find('<') {
        rest = &rest[lt + 1..];
        let Some(gt) = rest.find('>') else { break };
        let tag = &rest[..gt];
        rest = &rest[gt + 1..];
        let trimmed = tag.trim_start();
        if trimmed.starts_with('/') || trimmed.starts_with('!') || trimmed.starts_with('?') { continue; }
        let name_end = trimmed.find(|c: char| c.is_ascii_whitespace() || c == '/').unwrap_or(trimmed.len());
        let raw_name = &trimmed[..name_end];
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
    out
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
    let status = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", script])
        .env("DG_OUT", &tmp)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(0x0800_0000)
        .status()
        .ok()?;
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

fn export_raw_pins() -> Vec<RawPin> {
    let pins = if crate::sys::win10() {
        run_export("xml", true)
            .or_else(|| run_export("xml", false))
            .map(|s| parse_win10_xml(&s))
            .unwrap_or_default()
    } else {
        run_export("json", false)
            .map(|s| parse_win11_json(&s))
            .filter(|v| !v.is_empty())
            .or_else(|| run_export("xml", true).map(|s| parse_win10_xml(&s)))
            .unwrap_or_default()
    };
    if pins.is_empty() { legacy_startmenu_pins() } else { pins }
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

fn resolve_all(raw: &[RawPin]) -> Vec<StartPin> {
    unsafe { let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED); }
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
            let key = if !pin.aumid.is_empty() {
                format!("a:{}", pin.aumid.to_lowercase())
            } else {
                format!("t:{}", pin.target.to_lowercase())
            };
            if seen.insert(key) {
                out.push(pin);
            }
        }
    }
    out
}

/// 在 AppsFolder 全量列表中为系统开始菜单固定项寻找最匹配条目
pub fn match_app<'a>(pin: &StartPin, all: &'a [crate::launcher::Item]) -> Option<&'a crate::launcher::Item> {
    if let Some(it) = all.iter().find(|i| i.target.eq_ignore_ascii_case(&pin.target)) {
        return Some(it);
    }
    if !pin.aumid.is_empty() {
        let full = format!("{}{}", crate::launcher::PREFIX, pin.aumid);
        if let Some(it) = all.iter().find(|i| i.target.eq_ignore_ascii_case(&full)) {
            return Some(it);
        }
    }
    if !pin.exe.is_empty() {
        if !pin.name.is_empty() {
            if let Some(it) = all.iter().find(|i| i.tier < 2 && i.exe.eq_ignore_ascii_case(&pin.exe) && i.name.eq_ignore_ascii_case(&pin.name)) {
                return Some(it);
            }
        }
        let mut by_exe = all.iter().filter(|i| i.tier == 0 && i.exe.eq_ignore_ascii_case(&pin.exe));
        if let (Some(first), None) = (by_exe.next(), by_exe.next()) {
            return Some(first);
        }
    }
    if !pin.name.is_empty() {
        if let Some(it) = all.iter().find(|i| i.tier < 2 && i.name.eq_ignore_ascii_case(&pin.name)) {
            return Some(it);
        }
    }
    None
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
            parse_win11_json(json),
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
            parse_win10_xml(xml),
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
    fn match_app_prefers_exact_then_aumid_then_exe_then_name() {
        let all = vec![
            crate::launcher::Item::new("Microsoft Edge", "MSEdge", "C:\\Program Files\\Edge\\msedge.exe", ""),
            crate::launcher::Item::new("计算器", "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App", "", ""),
        ];
        let p_uwp = StartPin { name: "Calculator".into(), target: "shell:AppsFolder\\Microsoft.WindowsCalculator_8wekyb3d8bbwe!App".into(), aumid: "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App".into(), exe: String::new() };
        assert_eq!(match_app(&p_uwp, &all).map(|i| i.name.as_str()), Some("计算器"));

        let p_lnk = StartPin { name: "Edge".into(), target: "C:\\ProgramData\\...\\Microsoft Edge.lnk".into(), aumid: "MSEdge".into(), exe: "msedge".into() };
        assert_eq!(match_app(&p_lnk, &all).map(|i| i.name.as_str()), Some("Microsoft Edge"));

        let p_exe = StartPin { name: "Edge".into(), target: "C:\\edge.lnk".into(), aumid: String::new(), exe: "msedge".into() };
        assert_eq!(match_app(&p_exe, &all).map(|i| i.name.as_str()), Some("Microsoft Edge"));
    }
}
