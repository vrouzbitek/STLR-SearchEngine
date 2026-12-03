//! Browse mode: a typed path (`C:\Users\`, `~\Downloads\pro`) lists that folder in the bar.
//! The text after the last separator filters the listing in RAM; the folder itself is read on a
//! blocking thread and cached for a moment, so typing a filter never touches the disk again.
//! Rename uses std::fs only (no shell / WinAPI). Natural name order and the rename checks follow
//! the ideas of rustyfiles' rf-core (MIT, (c) 2026 Özer Güzel), written anew here.
use crate::Hit;
use std::cmp::Ordering;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

/// Rows returned per keystroke; the bar shows 8 at a time and scrolls.
pub const MAX_ROWS: usize = 200;
/// A cached listing older than this is read again (async) on the next keystroke.
const FRESH: Duration = Duration::from_secs(2);
const CACHED_DIRS: usize = 8;

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    lower: String,
    pub is_dir: bool,
    pub size: u64,
}

type Listing = Arc<Vec<Entry>>;
static CACHE: LazyLock<Mutex<VecDeque<(String, Instant, Listing)>>> = LazyLock::new(Default::default);

/// `C:\a\b\fil` -> (`C:\a\b\`, `fil`). `~` is the user folder, `/` counts as `\`. None: not a path.
pub fn parse(query: &str) -> Option<(String, String)> {
    let q = query.trim_start().replace('/', "\\");
    let q = match q.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('\\') => {
            format!("{}{}", std::env::var("USERPROFILE").ok()?.trim_end_matches('\\'), if rest.is_empty() { "\\" } else { rest })
        }
        Some(_) => return None,
        None => q,
    };
    let b = q.as_bytes();
    let drive = b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\';
    let unc = q.starts_with("\\\\") && q[2..].matches('\\').count() >= 2; // \\server\share\ (share listing needs the share)
    if !drive && !unc {
        return None;
    }
    let cut = q.rfind('\\')? + 1;
    let mut dir = q[..cut].to_string();
    if drive {
        dir.replace_range(..1, &q[..1].to_ascii_uppercase());
    }
    Some((dir, q[cut..].to_string()))
}

fn read(dir: &str) -> std::io::Result<Vec<Entry>> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir)?.flatten() {
        // On Windows DirEntry::metadata comes from the directory enumeration itself: no extra disk hit per file.
        let Ok(md) = e.metadata() else { continue };
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            const HIDDEN_OR_SYSTEM: u32 = 0x2 | 0x4;
            if md.file_attributes() & HIDDEN_OR_SYSTEM != 0 {
                continue;
            }
        }
        let name = e.file_name().to_string_lossy().into_owned();
        // A symlink / junction to a folder browses like a folder.
        let is_dir = md.is_dir() || (md.file_type().is_symlink() && e.path().is_dir());
        out.push(Entry { lower: name.to_lowercase(), name, is_dir, size: if is_dir { 0 } else { md.len() } });
    }
    out.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| natural(&a.lower, &b.lower)));
    Ok(out)
}

/// Cached listing, re-read when stale. Called on a blocking thread.
fn listing(dir: &str) -> std::io::Result<Listing> {
    let key = dir.to_lowercase();
    if let Some((_, t, l)) = CACHE.lock().unwrap().iter().find(|(k, _, _)| *k == key) {
        if t.elapsed() < FRESH {
            return Ok(l.clone());
        }
    }
    let l: Listing = Arc::new(read(dir)?);
    let mut c = CACHE.lock().unwrap();
    c.retain(|(k, _, _)| *k != key);
    c.push_front((key, Instant::now(), l.clone()));
    c.truncate(CACHED_DIRS);
    Ok(l)
}

/// Drop a folder's cached listing (after a rename inside it).
pub fn invalidate(dir: &str) {
    let key = dir.to_lowercase();
    CACHE.lock().unwrap().retain(|(k, _, _)| *k != key);
}

/// Matches of `filter` in `entries`: best match first, then folders before files, then natural order.
pub fn filter(dir: &str, entries: &[Entry], filter: &str, max: usize) -> Vec<Hit> {
    let f = filter.to_lowercase();
    let mut picked: Vec<(u8, &Entry)> = if f.is_empty() {
        entries.iter().map(|e| (0, e)).collect()
    } else {
        entries.iter().filter_map(|e| Some((crate::score(&e.lower, &f)?, e))).collect()
    };
    picked.sort_by_key(|(s, _)| *s); // stable: keeps the listing's folder-first natural order within a score
    picked
        .into_iter()
        .take(max)
        .map(|(s, e)| Hit {
            name: e.name.clone(),
            path: format!("{dir}{}", e.name),
            kind: if e.is_dir { "folder" } else { "file" },
            score: s as f32,
            detail: Some(if e.is_dir { "Folder".into() } else { human_size(e.size) }),
            ..Default::default()
        })
        .collect()
}

#[derive(serde::Serialize, Default)]
pub struct Browse {
    pub dir: String,
    pub hits: Vec<Hit>,
    pub total: usize, // entries in the folder (before filtering)
    pub error: Option<String>,
}

/// Blocking: may read the disk on a cache miss. None when the query is not a path.
pub fn browse(query: &str) -> Option<Browse> {
    let (dir, f) = parse(query)?;
    Some(match listing(&dir) {
        Ok(l) => Browse { hits: filter(&dir, &l, &f, MAX_ROWS), total: l.len(), dir, error: None },
        Err(e) => Browse { dir, error: Some(e.to_string()), ..Default::default() },
    })
}

/// Rename inside the same folder. Refuses names Windows can't hold and never overwrites.
pub fn rename(path: &str, new_name: &str) -> Result<String, String> {
    let new_name = new_name.trim_end_matches([' ', '.']).trim_start();
    check_name(new_name)?;
    let src = Path::new(path);
    let parent = src.parent().ok_or("no parent folder")?;
    let dst = parent.join(new_name);
    let same = src.file_name().is_some_and(|n| n.to_string_lossy() == new_name);
    if same {
        return Ok(dst.to_string_lossy().into_owned());
    }
    // A case-only change (a.txt -> A.txt) is the same file on NTFS: allowed.
    let case_only = src.file_name().is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(new_name));
    if !case_only && dst.symlink_metadata().is_ok() {
        return Err(format!("\"{new_name}\" already exists"));
    }
    std::fs::rename(src, &dst).map_err(|e| e.to_string())?;
    invalidate(&format!("{}\\", parent.to_string_lossy().trim_end_matches('\\')));
    Ok(dst.to_string_lossy().into_owned())
}

const RESERVED: [&str; 22] = [
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8", "com9", "lpt1", "lpt2",
    "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

pub fn check_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("empty name".into());
    }
    if let Some(c) = name.chars().find(|c| matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || (*c as u32) < 32) {
        return Err(format!("\"{c}\" is not allowed in a name"));
    }
    let stem = name.split('.').next().unwrap_or("").to_ascii_lowercase();
    if RESERVED.contains(&stem.as_str()) {
        return Err(format!("\"{name}\" is reserved by Windows"));
    }
    Ok(())
}

/// "file2" < "file10"; digit runs compare by value, the rest by char. Both lowercase.
pub fn natural(a: &str, b: &str) -> Ordering {
    let (mut x, mut y) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (x.peek().copied(), y.peek().copied()) {
            (None, None) => return a.cmp(b),
            (None, _) => return Ordering::Less,
            (_, None) => return Ordering::Greater,
            (Some(c), Some(d)) if c.is_ascii_digit() && d.is_ascii_digit() => {
                let take = |it: &mut std::iter::Peekable<std::str::Chars>| {
                    let mut s = String::new();
                    while let Some(c) = it.peek().copied().filter(char::is_ascii_digit) {
                        s.push(c);
                        it.next();
                    }
                    s
                };
                let (n, m) = (take(&mut x), take(&mut y));
                let (n, m) = (n.trim_start_matches('0'), m.trim_start_matches('0'));
                let o = n.len().cmp(&m.len()).then_with(|| n.cmp(m));
                if o != Ordering::Equal {
                    return o;
                }
            }
            (Some(c), Some(d)) => {
                if c != d {
                    return c.cmp(&d);
                }
                x.next();
                y.next();
            }
        }
    }
}

pub fn human_size(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{n} B") } else if v < 10.0 { format!("{v:.1} {}", UNITS[i]) } else { format!("{v:.0} {}", UNITS[i]) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("stlr-browse-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn dir_str(d: &Path) -> String {
        format!("{}\\", d.to_string_lossy().trim_end_matches('\\'))
    }

    #[test]
    fn parses_paths() {
        assert_eq!(parse(r"c:\Users\wo"), Some((r"C:\Users\".into(), "wo".into())));
        assert_eq!(parse("C:/Users/"), Some((r"C:\Users\".into(), "".into())));
        assert_eq!(parse(r"D:\"), Some((r"D:\".into(), "".into())));
        assert_eq!(parse(r"\\nas\share\mu"), Some((r"\\nas\share\".into(), "mu".into())));
        assert_eq!(parse(r"\\nas"), None);
        assert_eq!(parse("C:"), None, "drive-relative paths are not browsed");
        assert_eq!(parse("spotify"), None);
        assert_eq!(parse("~x"), None);
        if let Ok(home) = std::env::var("USERPROFILE") {
            let (dir, f) = parse(r"~\Down").unwrap();
            assert_eq!(dir, format!("{}\\", home.trim_end_matches('\\')));
            assert_eq!(f, "Down");
        }
    }

    #[test]
    fn natural_order() {
        let mut v = vec!["file10", "file2", "file1", "a", "file02b"];
        v.sort_by(|a, b| natural(a, b));
        assert_eq!(v, ["a", "file1", "file2", "file02b", "file10"]);
    }

    #[test]
    fn lists_filters_and_sorts() {
        let d = tmp("list");
        std::fs::create_dir(d.join("zeta")).unwrap();
        std::fs::write(d.join("alpha10.txt"), "x").unwrap();
        std::fs::write(d.join("alpha2.txt"), "xyz").unwrap();
        std::fs::write(d.join("report.pdf"), "").unwrap();
        let b = browse(&dir_str(&d)).unwrap();
        assert!(b.error.is_none());
        assert_eq!(b.total, 4);
        let names: Vec<_> = b.hits.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(names, ["zeta", "alpha2.txt", "alpha10.txt", "report.pdf"], "folders first, natural order");
        assert_eq!(b.hits[0].kind, "folder");
        assert_eq!(b.hits[1].detail.as_deref(), Some("3 B"));
        assert_eq!(b.hits[1].path, format!("{}alpha2.txt", dir_str(&d)));

        let f = browse(&format!("{}rep", dir_str(&d))).unwrap();
        assert_eq!(f.hits[0].name, "report.pdf");
        assert_eq!(f.hits.len(), 1);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn missing_folder_reports_error() {
        let b = browse(r"Q:\definitely\not\here\").unwrap();
        assert!(b.error.is_some());
        assert!(b.hits.is_empty());
    }

    #[test]
    fn renames_safely() {
        let d = tmp("rename");
        std::fs::write(d.join("a.txt"), "1").unwrap();
        std::fs::write(d.join("b.txt"), "2").unwrap();
        let a = d.join("a.txt").to_string_lossy().into_owned();
        let _ = browse(&dir_str(&d)); // cache the listing
        assert!(rename(&a, "b.txt").unwrap_err().contains("exists"), "never overwrites");
        assert!(rename(&a, "x?.txt").is_err());
        assert!(rename(&a, "con.txt").is_err());
        let new = rename(&a, "c.txt").unwrap();
        assert!(Path::new(&new).exists() && !Path::new(&a).exists());
        let names: Vec<_> = browse(&dir_str(&d)).unwrap().hits.into_iter().map(|h| h.name).collect();
        assert!(names.contains(&"c.txt".to_string()), "cache invalidated after rename: {names:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn sizes() {
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(1536), "1.5 KB");
        assert_eq!(human_size(50 * 1024 * 1024), "50 MB");
    }
}
