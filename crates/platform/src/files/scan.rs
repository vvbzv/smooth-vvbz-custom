//! Looks through the user's own folders while somebody waits, for when nobody keeps an index. Nothing is kept afterwards.
use super::{home, words, Hit, OF_NO_USE};
use smooth_core::search::{file_rank, plain};
use std::cmp::Reverse;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN;
use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_LOWEST};

/// More are hardly faster, and would take a small processor away from everybody else.
const THREADS: usize = 4;
/// On a slow disk what was found so far is shown this often.
const PATIENCE: Duration = Duration::from_secs(1);

/// The best match first, and of those the newest.
type Place = ((u8, usize), Reverse<SystemTime>);

#[derive(Default)]
struct Work {
    folders: Vec<PathBuf>,
    /// How many threads are in a folder, and may come back with more of them.
    busy: usize,
    found: Vec<(Place, Hit)>,
}
impl Work {
    fn done(&self) -> bool {
        self.busy == 0 && self.folders.is_empty()
    }
    /// In order, and no more than are needed.
    fn trim(&mut self, max: usize) {
        self.found.sort_by_key(|f| f.0);
        self.found.truncate(max);
    }
}

/// Files and folders under the user's profile whose name contains every word of `query`, for as long as they are `wanted`.
/// `tell` can hear more than once, each time with everything so far: what it was told stays where it is.
/// `skip_dev`: stay out of what tools for developers keep and build, which can be most of all files.
pub fn scan(query: &str, max: usize, skip_dev: bool, wanted: &(dyn Fn() -> bool + Sync), tell: impl FnMut(&[Hit])) {
    if let Some(home) = home() {
        look(Path::new(&home), query, max, skip_dev, wanted, tell);
    }
}

fn look(root: &Path, query: &str, max: usize, skip_dev: bool, wanted: &(dyn Fn() -> bool + Sync), mut tell: impl FnMut(&[Hit])) {
    let words: Vec<String> = words(query).map(|w| plain(&w)).filter(|w| !w.is_empty()).collect();
    if words.is_empty() || max == 0 {
        return tell(&[]);
    }
    let work = Mutex::new(Work { folders: vec![root.to_path_buf()], ..Default::default() });
    let (more, over) = (Condvar::new(), Condvar::new());
    let help = || {
        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_LOWEST);
        }
        let mut w = work.lock().unwrap();
        while wanted() && !w.done() {
            let Some(folder) = w.folders.pop() else {
                w = more.wait(w).unwrap();
                continue;
            };
            w.busy += 1;
            drop(w);
            let (deeper, found) = read(&folder, &words, skip_dev, wanted);
            w = work.lock().unwrap();
            w.busy -= 1;
            w.folders.extend(deeper);
            w.found.extend(found);
            if w.found.len() > 32 * max {
                w.trim(max);
            }
            more.notify_all();
        }
        more.notify_all();
        over.notify_all();
    };
    std::thread::scope(|s| {
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).min(THREADS);
        let started = (0..threads).filter(|_| std::thread::Builder::new().name("files-scan".into()).stack_size(512 * 1024).spawn_scoped(s, help).is_ok()).count();
        let mut shown: Vec<Hit> = vec![];
        let mut next = Instant::now() + PATIENCE;
        let mut w = work.lock().unwrap();
        while started > 0 && wanted() {
            let done = w.done();
            // Something better may still come, so only half of the places are given away before the end.
            let room = if done { max } else { max / 2 }.saturating_sub(shown.len());
            if done || Instant::now() >= next && room > 0 && !w.found.is_empty() {
                w.trim(max);
                let n = room.min(w.found.len());
                shown.extend(w.found.drain(..n).map(|f| f.1));
                tell(&shown);
                if done {
                    break;
                }
            }
            if Instant::now() >= next {
                next = Instant::now() + PATIENCE;
            }
            w = over.wait_timeout(w, next.saturating_duration_since(Instant::now())).unwrap().0;
        }
    });
}

/// The folders in a folder that are worth a look, and what in it has all the words in its name.
fn read(folder: &Path, words: &[String], skip_dev: bool, wanted: &dyn Fn() -> bool) -> (Vec<PathBuf>, Vec<(Place, Hit)>) {
    let (mut deeper, mut found) = (vec![], vec![]);
    for f in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        if !wanted() {
            break;
        }
        // Windows has told this together with the name. Links could lead round in circles.
        let Ok(m) = f.metadata() else { continue };
        if m.is_symlink() || m.file_attributes() & FILE_ATTRIBUTE_HIDDEN.0 != 0 {
            continue;
        }
        let name = f.file_name().to_string_lossy().into_owned();
        // Cargo and others mark a folder like this when all in it can be made again.
        if skip_dev && name == "CACHEDIR.TAG" {
            return (vec![], vec![]);
        }
        if m.is_dir() {
            if OF_NO_USE.iter().any(|p| p.trim_matches('\\').eq_ignore_ascii_case(&name)) {
                continue;
            }
            if !(skip_dev && name.starts_with('.')) {
                deeper.push(f.path());
            }
        }
        let low = plain(&name);
        if words.iter().all(|w| low.contains(w)) {
            let place = (file_rank(&words.join(" "), &name), Reverse(m.modified().unwrap_or(SystemTime::UNIX_EPOCH)));
            found.push((place, Hit { name, path: f.path().to_string_lossy().into_owned(), folder: m.is_dir() }));
        }
    }
    (deeper, found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::HSTRING;
    use windows::Win32::Storage::FileSystem::SetFileAttributesW;

    fn names(root: &Path, query: &str, max: usize) -> Vec<String> {
        let mut last = None;
        look(root, query, max, true, &|| true, |hits| last = Some(hits.iter().map(|h| h.name.clone()).collect()));
        last.expect("an answer, even if it is nothing")
    }

    #[test]
    fn finds_the_best_name_first_and_then_the_newest() {
        let dir = std::env::temp_dir().join(format!("smooth-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let files = [
            r"tools\ReportMaker.exe",
            r"deep\report.txt",
            r"Report old.txt",
            r"Report new.txt",
            r"a\b\c\d\e\Annual REPORT 2026.pdf",
            r"Zdjęcia\Łódź.png",
            r"node_modules\report.js",
            r"AppData\report.txt",
            r"x\.git\report",
            r"secret\report.txt",
            "hidden report.txt",
        ];
        for (age, f) in files.iter().enumerate() {
            let f = dir.join(f);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            let f = std::fs::File::create(f).unwrap();
            f.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000 + 1000 * age as u64)).unwrap();
        }
        std::fs::create_dir_all(dir.join("Reports")).unwrap();
        for hidden in ["secret", "hidden report.txt"] {
            unsafe { SetFileAttributesW(&HSTRING::from(dir.join(hidden).as_os_str()), FILE_ATTRIBUTE_HIDDEN) }.unwrap();
        }
        // The folder was made just now.
        assert_eq!(names(&dir, "report", 8), ["report.txt", "ReportMaker.exe", "Reports", "Report new.txt", "Report old.txt", "Annual REPORT 2026.pdf"]);
        assert_eq!(names(&dir, "report", 1), ["report.txt"]);
        assert_eq!(names(&dir, "2026 annual", 8), ["Annual REPORT 2026.pdf"], "in any order");
        assert_eq!(names(&dir, "lodz", 8), ["Łódź.png"], "without the accents");
        for nothing in ["report nowhere", "", " * ", "node_modules"] {
            assert!(names(&dir, nothing, 8).is_empty(), "{nothing}");
        }
        assert!(names(&dir.join("not there"), "report", 8).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn stays_out_of_what_developers_tools_keep_if_wanted() {
        let dir = std::env::temp_dir().join(format!("smooth-scan-dev-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for f in [r".tool\deep\report.a", r"target\CACHEDIR.TAG", r"target\report.b", r"target\deep\report.c", r"work\report.d", ".report"] {
            let f = dir.join(f);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, "").unwrap();
        }
        let found = |query, skip_dev| {
            let mut last = vec![];
            look(&dir, query, 8, skip_dev, &|| true, |hits| last = hits.iter().map(|h| h.name.clone()).collect());
            last.sort();
            last
        };
        assert_eq!(found("report", true), [".report", "report.d"]);
        assert_eq!(found("report", false), [".report", "report.a", "report.b", "report.c", "report.d"]);
        assert_eq!((found("tool", true), found("target", true)), (vec![".tool".to_string()], vec!["target".to_string()]), "the folders themselves are found");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn stops_when_nobody_wants_to_know_any_more() {
        let dir = std::env::temp_dir().join(format!("smooth-scan-stop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for n in 0..50 {
            std::fs::create_dir_all(dir.join(format!("report {n}"))).unwrap();
        }
        look(&dir, "report", 8, true, &|| false, |_| panic!("told although nobody asked"));
        // In the middle of it, too.
        let asked = std::sync::atomic::AtomicUsize::new(0);
        look(&dir, "report", 8, true, &|| asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 20, |_| panic!("told too late"));
        assert!(asked.into_inner() < 40, "it went on for long");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
