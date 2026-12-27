//! Search inside files, ripgrep-style, using ripgrep's own libraries.
//!
//! Folders are walked in parallel like ripgrep does (respecting `.gitignore`),
//! so results are always exact.  Whole drives in full-drive mode take their
//! file list from the drive index instead, which skips walking millions of
//! folders.  Either way, worker threads search the files as they are listed.

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use crossbeam_channel::{Receiver, RecvTimeoutError, SendTimeoutError, Sender, bounded};
use globset::{Glob, GlobSet, GlobSetBuilder};
use grep_matcher::LineTerminator;
use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use grep_searcher::sinks::Lossy;
use grep_searcher::{BinaryDetection, Searcher, SearcherBuilder};
use ignore::{WalkBuilder, WalkState};

use crate::config::Config;
use crate::drive::{self, DriveIndex};

/// Longest line returned; longer ones (minified code, logs) are cut.
const MAX_LINE: usize = 400;

/// Longest wait before looking at the clock, the progress line or a stop again.
const TICK: Duration = Duration::from_millis(200);

/// How long a search that ran out of time waits for matches already found.
const STOP_GRACE: Duration = Duration::from_millis(200);

/// File types never worth reading for text, skipped unless globs or `binary`
/// say otherwise.  Binary files are also detected by content.
const BINARY_EXTENSIONS: &[&str] = &[
    "exe", "dll", "sys", "msi", "cab", "pdb", "lib", "obj", "o", "a", "so", "dylib", "class", "jar", "pyc", "zip",
    "7z", "rar", "gz", "tgz", "xz", "bz2", "zst", "iso", "img", "vhd", "vhdx", "vmdk", "jpg", "jpeg", "png", "gif",
    "bmp", "webp", "ico", "heic", "tif", "tiff", "psd", "mp3", "wav", "flac", "aac", "ogg", "m4a", "mp4", "mkv", "avi",
    "mov", "wmv", "webm", "ttf", "otf", "woff", "woff2", "pak", "bin", "dat", "db", "sqlite", "wmd",
];

#[derive(Clone, Debug, Default)]
pub struct GrepOptions {
    pub pattern: String,
    /// Files or folders to search.  A drive root (`C:\`) in full-drive mode is
    /// listed from the index; folders are walked unless `use_index`.
    pub paths: Vec<String>,
    pub ignore_case: bool,
    /// Treat the pattern as plain text, not a regular expression.
    pub fixed: bool,
    /// Only files whose name (or path, for globs with a slash) matches one of these.
    pub globs: Vec<String>,
    /// One result per matching file.
    pub files_only: bool,
    pub hidden: bool,
    /// Do not honour `.gitignore` and similar files when walking.
    pub no_ignore: bool,
    /// List folders on full-drive-mode drives from the index instead of walking them.
    pub use_index: bool,
    /// Also open files with binary extensions (binary content is still skipped).
    pub binary: bool,
    /// Stop after this many results (0 = no limit).
    pub limit: usize,
    pub timeout: Option<Duration>,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct GrepMatch {
    pub path: String,
    pub line: u64,
    pub text: String,
}

/// Where the files came from, per searched path.
#[derive(Clone, Debug, serde::Serialize)]
pub struct GrepSource {
    pub path: String,
    /// "index", "walk" or "file".
    pub listed_by: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct GrepReport {
    pub matches: Vec<GrepMatch>,
    pub files_searched: usize,
    pub files_matched: usize,
    /// False when stopped by the limit or the timeout.
    pub complete: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stopped_by: Option<&'static str>,
    /// Empty when the time ran out before the paths could be looked at.
    pub sources: Vec<GrepSource>,
    pub millis: f64,
}

enum Plan {
    File(String),
    Walk(String),
    Index(Box<DriveIndex>, String),
}

/// Which file names to open.
struct NameFilter {
    globs: Option<GlobSet>,
    binary: bool,
}

impl NameFilter {
    fn new(opts: &GrepOptions) -> Result<NameFilter> {
        let globs = if opts.globs.is_empty() {
            None
        } else {
            let mut b = GlobSetBuilder::new();
            for g in &opts.globs {
                b.add(Glob::new(&g.to_lowercase()).map_err(|e| anyhow!("bad glob {g:?}: {e}"))?);
            }
            Some(b.build()?)
        };
        Ok(NameFilter { globs, binary: opts.binary })
    }

    fn keep(&self, name: &[u8]) -> bool {
        match &self.globs {
            Some(set) => set.is_match(String::from_utf8_lossy(name).to_lowercase()),
            None => {
                self.binary
                    || name.rsplit(|&b| b == b'.').next().filter(|ext| ext.len() < name.len()).is_none_or(|ext| {
                        !BINARY_EXTENSIONS.iter().any(|known| known.as_bytes().eq_ignore_ascii_case(ext))
                    })
            }
        }
    }

    /// Globs containing a separator match the whole path; the rest match the name.
    fn keep_path(&self, path: &Path) -> bool {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        self.keep(name.as_bytes())
            || self.globs.as_ref().is_some_and(|set| set.is_match(path.to_string_lossy().to_lowercase()))
    }
}

/// Decide how each path is listed.
fn plan(cfg: &Config, opts: &GrepOptions, sources: &mut Vec<GrepSource>) -> Vec<Plan> {
    let mut plans = Vec::new();
    for raw in &opts.paths {
        let path = crate::paths::norm_search(raw);
        if Path::new(&crate::paths::verbatim(&path)).is_file() {
            sources.push(GrepSource { path: path.clone(), listed_by: "file", note: None });
            plans.push(Plan::File(path));
            continue;
        }
        let root = drive::normalize_root(&path).filter(|_| path.len() >= 2 && path.as_bytes()[1] == b':');
        let is_root = path.len() <= 3;
        let indexed = root.as_ref().is_some_and(|r| cfg.drives.iter().any(|d| d.eq_ignore_ascii_case(r)));
        if indexed && (is_root || opts.use_index) {
            let root = root.unwrap();
            let volume = drive::Volume::open(&root).ok();
            match DriveIndex::open(&cfg.home, &root, volume.as_ref()) {
                Ok((index, _)) => {
                    let note = volume.is_none().then(|| {
                        "file list from the saved index (a few minutes old without administrator rights)".to_string()
                    });
                    sources.push(GrepSource { path: path.clone(), listed_by: "index", note });
                    plans.push(Plan::Index(Box::new(index), path));
                    continue;
                }
                Err(e) if is_root => {
                    sources.push(GrepSource {
                        path: path.clone(),
                        listed_by: "walk",
                        note: Some(format!("index unavailable ({e}); walking")),
                    });
                }
                Err(_) => sources.push(GrepSource { path: path.clone(), listed_by: "walk", note: None }),
            }
        } else {
            sources.push(GrepSource { path: path.clone(), listed_by: "walk", note: None });
        }
        plans.push(Plan::Walk(path));
    }
    plans
}

/// How far a running search has got.
#[derive(Clone, Copy, Debug)]
pub struct GrepProgress {
    pub files_searched: usize,
    pub matches: usize,
    pub elapsed: Duration,
}

/// Search file contents.  `on_match` sees each result as it is found (from
/// the calling thread); the report holds them all.
pub fn grep(cfg: &Config, opts: &GrepOptions, on_match: impl FnMut(&GrepMatch)) -> Result<GrepReport> {
    grep_with_progress(cfg, opts, on_match, |_| {})
}

/// [`grep`], also calling `on_progress` from the calling thread at least every
/// 200 ms while the search runs, so a long search on a cold disk can show that
/// it is still working.
pub fn grep_with_progress(
    cfg: &Config,
    opts: &GrepOptions,
    on_match: impl FnMut(&GrepMatch),
    on_progress: impl FnMut(&GrepProgress),
) -> Result<GrepReport> {
    grep_opening(cfg, opts, |path| File::open(crate::paths::verbatim(path)), on_match, on_progress)
}

/// [`grep_with_progress`] with the function that opens each file.
///
/// The threads own what they use and are only waited for when the search runs
/// to its end.  One can be stuck in a read that Windows never completes, and a
/// search that has reached its timeout or limit must return without it.
fn grep_opening<R: Read>(
    cfg: &Config,
    opts: &GrepOptions,
    open: impl Fn(&str) -> io::Result<R> + Clone + Send + 'static,
    mut on_match: impl FnMut(&GrepMatch),
    mut on_progress: impl FnMut(&GrepProgress),
) -> Result<GrepReport> {
    let started = Instant::now();
    let matcher = RegexMatcherBuilder::new()
        .case_insensitive(opts.ignore_case)
        .fixed_strings(opts.fixed)
        .crlf(true)
        .build(&opts.pattern)
        .map_err(|e| anyhow!("bad pattern: {e}"))?;
    let filter = NameFilter::new(opts)?;
    if opts.paths.is_empty() {
        return Err(anyhow!("nothing to search"));
    }

    let stop = Arc::new(AtomicBool::new(false));
    let searched = Arc::new(AtomicUsize::new(0));
    let sources = Arc::new(Mutex::new(Vec::new()));
    let (path_tx, path_rx) = bounded::<String>(4096);
    let (hit_tx, hit_rx) = bounded::<GrepMatch>(1024);
    let deadline = opts.timeout.map(|t| started + t);
    let workers = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(2, 16);

    let mut threads = Vec::new();
    // Producer: list files into the path channel.
    threads.push({
        let (cfg, opts, stop, sources) = (cfg.clone(), opts.clone(), stop.clone(), sources.clone());
        std::thread::spawn(move || {
            let mut planned = Vec::new();
            let plans = plan(&cfg, &opts, &mut planned);
            *sources.lock().unwrap() = planned;
            for p in &plans {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                list(p, &opts, &filter, &stop, &path_tx);
            }
        })
    });
    // Workers: search each listed file.
    for _ in 0..workers {
        let (rx, tx, matcher, open) = (path_rx.clone(), hit_tx.clone(), matcher.clone(), open.clone());
        let (stop, searched, files_only) = (stop.clone(), searched.clone(), opts.files_only);
        threads.push(std::thread::spawn(move || search_files(rx, tx, &matcher, &stop, &searched, files_only, open)));
    }
    drop(path_rx);
    drop(hit_tx);

    // Collect on this thread.
    let mut matches = Vec::new();
    let mut files_matched = 0;
    let mut last_path = String::new();
    let mut stopped_by = None;
    // The deadline, then the end of the grace period after it.
    let mut until = deadline;
    loop {
        let left = until.map_or(TICK, |u| u.saturating_duration_since(Instant::now()));
        if left.is_zero() {
            if stopped_by.is_some() {
                break;
            }
            stopped_by = Some("timeout");
            stop.store(true, Ordering::Relaxed);
            until = Some(Instant::now() + STOP_GRACE);
            continue;
        }
        match hit_rx.recv_timeout(left.min(TICK)) {
            Ok(m) => {
                if m.path != last_path {
                    files_matched += 1;
                    last_path.clone_from(&m.path);
                }
                on_match(&m);
                matches.push(m);
                if opts.limit > 0 && matches.len() >= opts.limit {
                    stopped_by.get_or_insert("limit");
                    break;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        on_progress(&GrepProgress {
            files_searched: searched.load(Ordering::Relaxed),
            matches: matches.len(),
            elapsed: started.elapsed(),
        });
    }
    stop.store(true, Ordering::Relaxed);
    if stopped_by.is_none() {
        for t in threads {
            t.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        }
    }
    let sources = std::mem::take(&mut *sources.lock().unwrap());
    // The loop can end before reporting the last files searched; report the totals.
    on_progress(&GrepProgress {
        files_searched: searched.load(Ordering::Relaxed),
        matches: matches.len(),
        elapsed: started.elapsed(),
    });
    // Files can interleave between workers; count distinct ones.
    if !opts.files_only {
        let mut paths: Vec<&str> = matches.iter().map(|m| m.path.as_str()).collect();
        paths.sort_unstable();
        paths.dedup();
        files_matched = paths.len();
    }
    Ok(GrepReport {
        matches,
        files_searched: searched.load(Ordering::Relaxed),
        files_matched,
        complete: stopped_by.is_none(),
        stopped_by,
        sources,
        millis: started.elapsed().as_secs_f64() * 1000.0,
    })
}

/// Queue a file for the workers; false once the search has stopped.  A worker
/// stuck in a read keeps the queue open without emptying it, so waiting for
/// room must notice the stop too.
fn queue(mut path: String, stop: &AtomicBool, tx: &Sender<String>) -> bool {
    while !stop.load(Ordering::Relaxed) {
        match tx.send_timeout(path, TICK) {
            Ok(()) => return true,
            Err(SendTimeoutError::Timeout(unsent)) => path = unsent,
            Err(SendTimeoutError::Disconnected(_)) => return false,
        }
    }
    false
}

/// Send the files of one planned path to the workers.
fn list(plan: &Plan, opts: &GrepOptions, filter: &NameFilter, stop: &AtomicBool, tx: &Sender<String>) {
    match plan {
        Plan::File(path) => {
            queue(path.clone(), stop, tx);
        }
        Plan::Index(index, dir) => {
            index.for_each_file_under(dir, opts.hidden, |name| filter.keep(name), |path| queue(path, stop, tx));
        }
        Plan::Walk(dir) => {
            let walker = WalkBuilder::new(dir)
                .hidden(!opts.hidden)
                .ignore(!opts.no_ignore)
                .git_ignore(!opts.no_ignore)
                .git_global(!opts.no_ignore)
                .git_exclude(!opts.no_ignore)
                .parents(!opts.no_ignore)
                .build_parallel();
            walker.run(|| {
                Box::new(move |entry| {
                    if stop.load(Ordering::Relaxed) {
                        return WalkState::Quit;
                    }
                    let Ok(entry) = entry else { return WalkState::Continue };
                    if entry.file_type().is_some_and(|t| t.is_file())
                        && filter.keep_path(entry.path())
                        && !queue(entry.path().to_string_lossy().into_owned(), stop, tx)
                    {
                        return WalkState::Quit;
                    }
                    WalkState::Continue
                })
            });
        }
    }
}

/// Reads from `inner` until the search is told to stop, so a large file does
/// not have to be read to its end first.
struct UntilStopped<'a, R> {
    inner: R,
    stop: &'a AtomicBool,
}

impl<R: Read> Read for UntilStopped<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.stop.load(Ordering::Relaxed) {
            return Err(io::Error::other("search stopped"));
        }
        self.inner.read(buf)
    }
}

fn search_files<R: Read>(
    rx: Receiver<String>,
    tx: Sender<GrepMatch>,
    matcher: &RegexMatcher,
    stop: &AtomicBool,
    searched: &AtomicUsize,
    files_only: bool,
    open: impl Fn(&str) -> io::Result<R>,
) {
    let mut searcher: Searcher = SearcherBuilder::new()
        .binary_detection(BinaryDetection::quit(0))
        .line_terminator(LineTerminator::crlf())
        .line_number(true)
        .build();
    for path in rx {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        searched.fetch_add(1, Ordering::Relaxed);
        let Ok(file) = open(&path) else { continue };
        let _ = searcher.search_reader(
            matcher,
            UntilStopped { inner: file, stop },
            Lossy(|line, text| {
                let text = text.trim_end_matches(['\r', '\n']);
                let cut = text.char_indices().nth(MAX_LINE).map_or(text.len(), |(i, _)| i);
                let m = GrepMatch { path: path.clone(), line, text: text[..cut].to_string() };
                Ok(tx.send(m).is_ok() && !files_only && !stop.load(Ordering::Relaxed))
            }),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts(pattern: &str, dir: &Path) -> GrepOptions {
        GrepOptions { pattern: pattern.into(), paths: vec![dir.to_string_lossy().into_owned()], ..Default::default() }
    }

    fn found(report: &GrepReport) -> Vec<(String, u64)> {
        let mut v: Vec<_> = report
            .matches
            .iter()
            .map(|m| (Path::new(&m.path).file_name().unwrap().to_string_lossy().into_owned(), m.line))
            .collect();
        v.sort();
        v
    }

    fn tree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        std::fs::create_dir_all(p.join("src")).unwrap();
        std::fs::write(p.join("src/main.rs"), "fn main() {\r\n    println!(\"Hello\");\r\n}\r\n").unwrap();
        std::fs::write(p.join("notes.txt"), "hello world\nnothing here\nHELLO again\n").unwrap();
        std::fs::write(p.join("blob.dat"), b"hello\0binary").unwrap();
        std::fs::write(p.join("data.bin.txt"), b"hello\0\0\0 binary content").unwrap();
        dir
    }

    #[test]
    fn finds_lines_with_numbers_and_skips_binary_files() {
        let dir = tree();
        let cfg = Config::default();
        let r = grep(&cfg, &GrepOptions { ignore_case: true, ..opts("hello", dir.path()) }, |_| {}).unwrap();
        assert_eq!(found(&r), [("main.rs".into(), 2), ("notes.txt".into(), 1), ("notes.txt".into(), 3)]);
        assert_eq!((r.files_matched, r.complete), (2, true));
        let strict = grep(&cfg, &opts("hello", dir.path()), |_| {}).unwrap();
        assert_eq!(found(&strict), [("notes.txt".into(), 1)]);
    }

    #[test]
    fn line_ends_and_regexes() {
        let dir = tree();
        let r = grep(&Config::default(), &opts(r"^\}$", dir.path()), |_| {}).unwrap();
        assert_eq!(found(&r), [("main.rs".into(), 3)], "CRLF lines match `$`");
        assert_eq!(r.matches[0].text, "}");
        let fixed = GrepOptions { fixed: true, ..opts("println!(", dir.path()) };
        assert_eq!(grep(&Config::default(), &fixed, |_| {}).unwrap().matches.len(), 1);
        assert!(grep(&Config::default(), &opts("(", dir.path()), |_| {}).is_err(), "bad regex is an error");
    }

    #[test]
    fn globs_files_only_and_limits() {
        let dir = tree();
        let cfg = Config::default();
        let rs = GrepOptions { globs: vec!["*.RS".into()], ignore_case: true, ..opts("hello", dir.path()) };
        assert_eq!(found(&grep(&cfg, &rs, |_| {}).unwrap()), [("main.rs".into(), 2)]);
        let files = GrepOptions { files_only: true, ignore_case: true, ..opts("hello", dir.path()) };
        assert_eq!(grep(&cfg, &files, |_| {}).unwrap().matches.len(), 2);
        let limited = GrepOptions { limit: 1, ignore_case: true, ..opts("hello", dir.path()) };
        let r = grep(&cfg, &limited, |_| {}).unwrap();
        assert_eq!((r.matches.len(), r.complete, r.stopped_by), (1, false, Some("limit")));
    }

    #[test]
    fn gitignored_files_are_skipped_unless_asked() {
        let dir = tree();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        std::fs::write(dir.path().join(".gitignore"), "notes.txt\n").unwrap();
        let cfg = Config::default();
        assert!(found(&grep(&cfg, &opts("world", dir.path()), |_| {}).unwrap()).is_empty());
        let all = GrepOptions { no_ignore: true, ..opts("world", dir.path()) };
        assert_eq!(found(&grep(&cfg, &all, |_| {}).unwrap()), [("notes.txt".into(), 1)]);
    }

    /// A file with one matching line, followed by whatever `then` does when read.
    struct Fake<F>(&'static [u8], F);

    impl<F: FnMut(&mut [u8]) -> io::Result<usize>> Read for Fake<F> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.0.is_empty() { (self.1)(buf) } else { self.0.read(buf) }
        }
    }

    /// Search a folder in which reading `notes.txt` never returns, as with a
    /// device or a dead network share.
    fn grep_with_stuck_file(opts: &GrepOptions) -> GrepReport {
        // Dropped at the end of the search, which lets the stuck thread go.
        let (_release, stuck) = bounded::<()>(0);
        let open = move |path: &str| {
            let (stuck, sticks) = (stuck.clone(), path.ends_with("notes.txt"));
            Ok(Fake(b"hello\n", move |_: &mut [u8]| {
                if sticks {
                    let _ = stuck.recv();
                }
                Ok(0)
            }))
        };
        grep_opening(&Config::default(), opts, open, |_| {}, |_| {}).unwrap()
    }

    #[test]
    fn timeout_ends_a_search_stuck_in_a_read() {
        let dir = tree();
        let o = GrepOptions { timeout: Some(Duration::from_millis(500)), ..opts("hello", dir.path()) };
        let r = grep_with_stuck_file(&o);
        assert_eq!((r.complete, r.stopped_by), (false, Some("timeout")));
        assert!((500.0..5000.0).contains(&r.millis), "took {} ms", r.millis);
        let names: Vec<String> = found(&r).into_iter().map(|(name, _)| name).collect();
        assert!(names.contains(&"main.rs".to_string()), "matches found before the timeout are kept: {names:?}");
        assert_eq!(r.sources.len(), 1);
    }

    #[test]
    fn limit_ends_a_search_stuck_in_a_read() {
        let dir = tree();
        // The timeout only keeps a failure from hanging the test.
        let o = GrepOptions { limit: 1, timeout: Some(Duration::from_secs(20)), ..opts("hello", dir.path()) };
        let r = grep_with_stuck_file(&o);
        assert_eq!((r.matches.len(), r.stopped_by), (1, Some("limit")));
    }

    #[test]
    fn timeout_stops_reading_an_endless_file() {
        let dir = tree();
        let (closed_tx, closed) = bounded::<()>(0);
        let open = move |_: &str| {
            let still_open = closed_tx.clone();
            Ok(Fake(b"hello\n", move |buf: &mut [u8]| {
                let _ = &still_open;
                buf.fill(b'\n');
                Ok(buf.len())
            }))
        };
        let o = GrepOptions { timeout: Some(Duration::from_millis(300)), ..opts("hello", dir.path()) };
        let r = grep_opening(&Config::default(), &o, open, |_| {}, |_| {}).unwrap();
        assert_eq!(r.stopped_by, Some("timeout"));
        assert!(r.millis < 5000.0, "took {} ms", r.millis);
        // Every reader is dropped soon after, so no thread goes on reading.
        assert_eq!(closed.recv_timeout(Duration::from_secs(10)), Err(RecvTimeoutError::Disconnected));
    }

    #[test]
    fn files_named_like_devices_are_searched() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["con.py", "nul.txt", "plain.txt"] {
            let path = dir.path().join(name).to_string_lossy().into_owned();
            std::fs::write(crate::paths::verbatim(&path), "hello\n").unwrap();
        }
        // Without the timeout a failure would wait for the keyboard.
        let o = GrepOptions { timeout: Some(Duration::from_secs(20)), ..opts("hello", dir.path()) };
        let r = grep(&Config::default(), &o, |_| {}).unwrap();
        assert_eq!(found(&r), [("con.py".into(), 1), ("nul.txt".into(), 1), ("plain.txt".into(), 1)]);
        assert!(r.complete);
        assert!(r.matches.iter().all(|m| !m.path.starts_with(r"\\?\")), "paths are shown as usual");
        // The same files named one by one.
        for m in &r.matches {
            let named = GrepOptions { paths: vec![m.path.clone()], ..o.clone() };
            let r = grep(&Config::default(), &named, |_| {}).unwrap();
            assert_eq!((r.matches.len(), r.sources[0].listed_by), (1, "file"), "{}", m.path);
            assert_eq!(r.matches[0].path, m.path);
        }
        let device = GrepOptions { paths: vec!["nul".into()], ..o.clone() };
        assert_eq!(grep(&Config::default(), &device, |_| {}).unwrap().files_searched, 0, "a real device is not read");
        dir.close().expect("the folder and its files can be removed");
    }

    #[test]
    fn reports_progress_until_done() {
        let dir = tree();
        let mut last = None;
        let r =
            grep_with_progress(&Config::default(), &opts("hello", dir.path()), |_| {}, |p| last = Some(*p)).unwrap();
        let last = last.expect("progress is reported at least once");
        assert_eq!((last.files_searched, last.matches), (r.files_searched, r.matches.len()));
    }
}
