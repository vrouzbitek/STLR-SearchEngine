use crate::{score, Hit};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

#[derive(Clone, Debug)]
struct App {
    name: String,
    lower: String,
    path: String,
}

// Filled once by a background thread at startup; searches before that return nothing.
static APPS: RwLock<Vec<App>> = RwLock::new(Vec::new());

/// Store/MSIX apps without a Start Menu shortcut (e.g. Claude desktop) are indexed by their shell parsing name,
/// `shell:AppsFolder\<AppUserModelID>`: ShellExecute launches it and the shell renders its icon.
pub const STORE_PREFIX: &str = r"shell:AppsFolder\";

pub fn index() {
    let mut out = Vec::new();
    for var in ["ProgramData", "APPDATA"] {
        if let Ok(base) = std::env::var(var) {
            walk(&PathBuf::from(base).join(r"Microsoft\Windows\Start Menu\Programs"), &mut out);
        }
    }
    sort_dedup(&mut out);
    // Shortcuts are searchable right away; Store apps (COM enumeration + .lnk resolving, ~100+ ms) follow.
    *APPS.write().unwrap() = out.clone();
    // Resolving here also warms the .lnk cache, so the later prewarm_targets() is free.
    let linked: HashSet<String> = out.iter().filter_map(|a| crate::switcher::resolve(&a.path)).collect();
    let merged = merge_store(out, store_apps(), &linked);
    *APPS.write().unwrap() = merged;
}

// Same shortcut often exists in both Start Menu roots. Stable sort: earlier entries (shortcuts) win on equal names.
fn sort_dedup(apps: &mut Vec<App>) {
    apps.sort_by(|a, b| a.lower.cmp(&b.lower));
    apps.dedup_by(|a, b| a.lower == b.lower);
}

/// Add Store apps that no shortcut already points to (`linked`: resolved .lnk targets, "aumid:<id>" for Store ones).
fn merge_store(mut apps: Vec<App>, store: Vec<App>, linked: &HashSet<String>) -> Vec<App> {
    apps.extend(store.into_iter().filter(|a| store_app_id(&a.path).is_some_and(|id| !linked.contains(&crate::switcher::aumid_key(id)))));
    sort_dedup(&mut apps);
    apps
}

/// AppUserModelID of an indexed Store app path ("shell:AppsFolder\Claude_pzs8sxrjxfjjc!Claude" -> "Claude_pzs8sxrjxfjjc!Claude").
pub fn store_app_id(path: &str) -> Option<&str> {
    let head = path.get(..STORE_PREFIX.len())?;
    let id = &path[STORE_PREFIX.len()..];
    (head.eq_ignore_ascii_case(STORE_PREFIX) && is_packaged_aumid(id)).then_some(id)
}

/// Packaged AppUserModelID: "<Name>_<13-char publisher id>!<App>". All Apps also lists plain Win32 entries
/// (explicit AppIDs like "Microsoft.Office.WINWORD.EXE.15", "{GUID}\app.exe"); those come from shortcuts we index anyway.
fn is_packaged_aumid(id: &str) -> bool {
    let Some((family, app)) = id.split_once('!') else { return false };
    let Some((name, publisher)) = family.rsplit_once('_') else { return false };
    !name.is_empty()
        && !app.is_empty()
        && !app.contains(['\\', '/'])
        && publisher.len() == 13
        && publisher.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn store_app(id: &str, name: &str) -> Option<App> {
    let name = name.trim();
    let lower = name.to_lowercase();
    if !is_packaged_aumid(id) || name.is_empty() || lower.contains("uninstall") {
        return None;
    }
    Some(App { name: name.to_string(), lower, path: format!("{STORE_PREFIX}{id}") })
}

/// Packaged apps in Start's "All apps" list (shell:AppsFolder), with their localized display names.
fn store_apps() -> Vec<App> {
    use windows::Win32::System::Com::{CoInitializeEx, IBindCtx, COINIT_APARTMENTTHREADED};
    use windows::Win32::UI::Shell::*;
    let mut out = Vec::new();
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let Ok(folder) = SHGetKnownFolderItem::<IShellItem>(&FOLDERID_AppsFolder, KF_FLAG_DEFAULT, None) else { return out };
        let Ok(items) = folder.BindToHandler::<_, IEnumShellItems>(None::<&IBindCtx>, &BHID_EnumItems) else { return out };
        loop {
            let mut item = [None];
            let mut fetched = 0u32;
            if items.Next(&mut item, Some(&mut fetched)).is_err() || fetched == 0 {
                break;
            }
            let Some(item) = item[0].take() else { break };
            let (Some(id), Some(name)) = (display_name(&item, SIGDN_PARENTRELATIVEPARSING), display_name(&item, SIGDN_NORMALDISPLAY)) else {
                continue;
            };
            out.extend(store_app(&id, &name));
        }
    }
    out
}

unsafe fn display_name(item: &windows::Win32::UI::Shell::IShellItem, kind: windows::Win32::UI::Shell::SIGDN) -> Option<String> {
    use windows::Win32::System::Com::CoTaskMemFree;
    unsafe {
        let p = item.GetDisplayName(kind).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s
    }
}

/// Launch an indexed Store app ("shell:AppsFolder\<AUMID>"). None: not a Store app path.
pub fn launch_store(path: &str) -> Option<Result<(), String>> {
    use windows::core::{w, HSTRING};
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    store_app_id(path)?;
    let r = unsafe { ShellExecuteW(None, w!("open"), &HSTRING::from(path), None, None, SW_SHOWNORMAL) };
    Some(if r.0 as isize > 32 { Ok(()) } else { Err(format!("could not launch {path}")) })
}

/// (name, Start Menu path) of every indexed app.
pub fn all() -> Vec<(String, String)> {
    APPS.read().unwrap().iter().map(|a| (a.name.clone(), a.path.clone())).collect()
}

fn paths() -> Vec<String> {
    APPS.read().unwrap().iter().map(|a| a.path.clone()).collect()
}

/// Resolve every .lnk target once (feeds the "running" dot and cold-start seeding).
pub fn prewarm_targets() {
    for p in paths() {
        crate::switcher::resolve(&p);
    }
}

/// Extract every app icon once so icons are ready before the first keystroke (cold: 20-100ms each).
pub fn prewarm_icons() {
    for p in paths() {
        crate::icons::icon(&p, "app");
    }
}

/// Resolved target exe (lowercase) -> (name, Start Menu path). First entry wins on duplicates.
pub fn by_target() -> std::collections::HashMap<String, (String, String)> {
    let mut m = std::collections::HashMap::new();
    for a in APPS.read().unwrap().iter() {
        if let Some(t) = crate::switcher::resolve(&a.path) {
            m.entry(t).or_insert_with(|| (a.name.clone(), a.path.clone()));
        }
    }
    m
}

fn walk(dir: &Path, out: &mut Vec<App>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            walk(&p, out);
            continue;
        }
        let ext = p.extension().and_then(|x| x.to_str()).unwrap_or("").to_ascii_lowercase();
        if ext != "lnk" && ext != "exe" {
            continue;
        }
        let Some(name) = p.file_stem().and_then(|s| s.to_str()) else { continue };
        let lower = name.to_lowercase();
        if lower.contains("uninstall") {
            continue;
        }
        out.push(App { name: name.to_string(), lower, path: p.to_string_lossy().into_owned() });
    }
}

pub fn search(query: &str, max: usize) -> Vec<Hit> {
    let q = query.trim().to_lowercase();
    let apps = APPS.read().unwrap();
    let mut hits: Vec<(u8, &App)> = apps.iter().filter_map(|a| score(&a.lower, &q).map(|s| (s, a))).collect();
    hits.sort_by_key(|(s, a)| (*s, a.name.len()));
    hits.into_iter()
        .take(max)
        .map(|(s, a)| Hit { name: a.name.clone(), path: a.path.clone(), kind: "app", score: s as f32, ..Default::default() })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lnk(name: &str) -> App {
        App { name: name.into(), lower: name.to_lowercase(), path: format!(r"C:\SM\{name}.lnk") }
    }

    #[test]
    fn recognizes_packaged_app_ids_only() {
        assert!(is_packaged_aumid("Claude_pzs8sxrjxfjjc!Claude"));
        assert!(is_packaged_aumid("Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"));
        assert!(!is_packaged_aumid("Microsoft.Office.WINWORD.EXE.15"), "Win32 explicit AppID");
        assert!(!is_packaged_aumid(r"{6D809377-6AF0-444B-8957-A3773F02200E}\REAPER\reaper.exe"));
        assert!(!is_packaged_aumid("Chrome"));
        assert!(!is_packaged_aumid("127.0.0.1-79B5721F_x!App"), "publisher id must be 13 chars");
        assert!(!is_packaged_aumid("Claude_pzs8sxrjxfjjc!"));
    }

    #[test]
    fn store_paths_round_trip() {
        let app = store_app("Claude_pzs8sxrjxfjjc!Claude", " Claude ").unwrap();
        assert_eq!(app.name, "Claude");
        assert_eq!(app.path, r"shell:AppsFolder\Claude_pzs8sxrjxfjjc!Claude");
        assert_eq!(store_app_id(&app.path), Some("Claude_pzs8sxrjxfjjc!Claude"));
        assert_eq!(store_app_id(r"shell:appsfolder\Claude_pzs8sxrjxfjjc!Claude"), Some("Claude_pzs8sxrjxfjjc!Claude"));
        assert_eq!(store_app_id(r"C:\SM\Claude.lnk"), None);
        assert_eq!(store_app_id(r"shell:AppsFolder\Microsoft.Office.WINWORD.EXE.15"), None);
        assert!(store_app("Foo_pzs8sxrjxfjjc!App", "Uninstall Foo").is_none());
        assert!(store_app("Foo_pzs8sxrjxfjjc!App", "  ").is_none());
    }

    #[test]
    fn store_apps_without_a_shortcut_are_added() {
        let store = vec![
            store_app("Claude_pzs8sxrjxfjjc!Claude", "Claude").unwrap(),
            store_app("Microsoft.WindowsTerminal_8wekyb3d8bbwe!App", "Terminal").unwrap(),
            store_app("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify", "Spotify").unwrap(),
        ];
        // Terminal has a Store shortcut (resolves to its AUMID); Spotify has a plain shortcut with the same name.
        let linked: HashSet<String> = [crate::switcher::aumid_key("Microsoft.WindowsTerminal_8wekyb3d8bbwe!App")].into();
        let merged = merge_store(vec![lnk("Spotify"), lnk("Windows Terminal")], store, &linked);
        let paths: Vec<&str> = merged.iter().map(|a| a.path.as_str()).collect();
        assert_eq!(paths, [r"shell:AppsFolder\Claude_pzs8sxrjxfjjc!Claude", r"C:\SM\Spotify.lnk", r"C:\SM\Windows Terminal.lnk"]);
    }

    #[test]
    fn store_apps_are_searchable() {
        let linked = HashSet::new();
        *APPS.write().unwrap() = merge_store(vec![lnk("Blender")], vec![store_app("Claude_pzs8sxrjxfjjc!Claude", "Claude").unwrap()], &linked);
        let hit = search("cla", 1).pop().expect("Claude found");
        assert_eq!((hit.name.as_str(), hit.kind), ("Claude", "app"));
        assert_eq!(crate::switcher::resolve(&hit.path).as_deref(), Some("aumid:claude_pzs8sxrjxfjjc!claude"));
    }

    /// Manual, on a PC with Claude desktop from the Store and no Claude shortcut: it is indexed as a Store app.
    #[test]
    #[ignore]
    fn live_store_apps() {
        let t = std::time::Instant::now();
        let store = store_apps();
        println!("{} Store apps in {:?}", store.len(), t.elapsed());
        for a in &store {
            println!("  {} -> {}", a.name, a.path);
        }
        index();
        let hit = search("claude", 1).pop().expect("Claude indexed");
        println!("claude -> {} | icon: {}", hit.path, crate::icons::icon(&hit.path, "app").is_some());
    }
}
