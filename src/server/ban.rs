use cached::{Cached, TtlCache};
use jiff::Timestamp;
use notify_debouncer_full::notify::{EventKind, RecommendedWatcher, RecursiveMode};
use notify_debouncer_full::{
    DebounceEventHandler, DebounceEventResult, Debouncer, RecommendedCache, new_debouncer,
};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::ffi::OsString;
use std::fmt::{Display, Write as _};
use std::future::Future;
use std::io::SeekFrom;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tracing::warn;

#[derive(Eq, PartialEq, Copy, Clone, Debug)]
pub enum BanCheckResponse {
    Allowed,
    Banned,
    Pending,
}

/// A ban of a player's address: who was banned, by whom, when, and for how long.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ban {
    /// The name of the banned player.
    pub player_name: String,
    /// The name of the admin who made the ban.
    pub banned_by: String,
    /// When the ban was made.
    pub time: Timestamp,
    /// When the ban ends, or `None` if it lasts until it is removed.
    pub until: Option<Timestamp>,
}

pub trait BanCheck {
    fn check_ip_banned(&mut self, ip_addr: IpAddr) -> BanCheckResponse;
    fn ban_ip(&mut self, ip_addr: IpAddr, ban: &Ban);

    /// Removes all bans of an address.
    fn unban_ip(&mut self, ip_addr: IpAddr);

    fn clear_all_bans(&mut self);

    /// Whether bans were added from outside this server since the last call, such as by another
    /// server sharing the same ban file. The server then kicks the connected players whose
    /// address is banned, since bans are otherwise only checked when players join.
    fn take_bans_added(&mut self) -> bool {
        false
    }
}

impl<T> BanCheck for Box<T>
where
    T: BanCheck,
{
    fn check_ip_banned(&mut self, ip_addr: IpAddr) -> BanCheckResponse {
        self.as_mut().check_ip_banned(ip_addr)
    }

    fn ban_ip(&mut self, ip_addr: IpAddr, ban: &Ban) {
        self.as_mut().ban_ip(ip_addr, ban)
    }

    fn unban_ip(&mut self, ip_addr: IpAddr) {
        self.as_mut().unban_ip(ip_addr)
    }

    fn clear_all_bans(&mut self) {
        self.as_mut().clear_all_bans();
    }

    fn take_bans_added(&mut self) -> bool {
        self.as_mut().take_bans_added()
    }
}

/// When the bans of each banned address end. `None` is a ban that lasts until it is removed.
type BanEnds = HashMap<IpAddr, Option<Timestamp>>;

/// Whether a ban that ends at `until` is still in force at `now`.
fn in_force(until: Option<Timestamp>, now: Timestamp) -> bool {
    until.is_none_or(|until| until > now)
}

/// The later of two ban ends.
fn later_end(a: Option<Timestamp>, b: Option<Timestamp>) -> Option<Timestamp> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.max(b)),
        _ => None,
    }
}

/// Adds a ban ending at `until`. An address banned more than once stays banned until the latest
/// end.
fn add_ban(bans: &mut BanEnds, ip_addr: IpAddr, until: Option<Timestamp>) {
    bans.entry(ip_addr)
        .and_modify(|end| *end = later_end(*end, until))
        .or_insert(until);
}

fn ban_response(bans: &BanEnds, ip_addr: IpAddr, now: Timestamp) -> BanCheckResponse {
    match bans.get(&ip_addr) {
        Some(until) if in_force(*until, now) => BanCheckResponse::Banned,
        _ => BanCheckResponse::Allowed,
    }
}

pub struct InMemoryBanCheck {
    bans: BanEnds,
}

impl Default for InMemoryBanCheck {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryBanCheck {
    pub fn new() -> Self {
        Self {
            bans: BanEnds::new(),
        }
    }
}

impl BanCheck for InMemoryBanCheck {
    fn check_ip_banned(&mut self, ip_addr: IpAddr) -> BanCheckResponse {
        ban_response(&self.bans, ip_addr, Timestamp::now())
    }

    fn ban_ip(&mut self, ip_addr: IpAddr, ban: &Ban) {
        add_ban(&mut self.bans, ip_addr, ban.until);
    }

    fn unban_ip(&mut self, ip_addr: IpAddr) {
        self.bans.remove(&ip_addr);
    }

    fn clear_all_bans(&mut self) {
        self.bans.clear();
    }
}

/// Bans kept in a text file, which several servers can share.
///
/// Each line is an address, optionally followed by `until` and the time the ban ends, and
/// optionally a comment starting with `#`. The server writes who was banned, by whom and when in
/// the comment:
///
/// ```text
/// 203.0.113.7 until 2026-12-09T14:03:00Z # Player, banned by Admin at 2026-12-08T14:03:00Z
/// ```
///
/// A ban is appended to the file and /clearbans empties it, so the file is never left half
/// written, and servers sharing it don't overwrite each other's bans. /unban writes the file
/// without that address's lines to a new file and renames it over the old one. Other lines, such
/// as comments, are kept. Servers make these changes while holding a lock on a `.lock` file next
/// to the ban file, so they never make them at the same time. The file is reloaded when it
/// changes, whether another server or someone editing it changed it.
///
/// All reading and writing of the file happens in order in one background task, so that a
/// reload never undoes a change this server has made but not yet written.
pub struct FileBanCheck {
    state: Arc<Mutex<BanFileState>>,
    /// Wakes the task that writes and reloads the file.
    wake: UnboundedSender<()>,
    // Only held so the ban file stays watched while this exists
    _watcher: Debouncer<RecommendedWatcher, RecommendedCache>,
}

#[derive(Default)]
struct BanFileState {
    /// The bans in the file, with the changes not yet written to it applied on top.
    bans: BanEnds,
    /// Changes made on this server that have not been written to the file yet, oldest first.
    unwritten: Vec<BanFileChange>,
    /// Bans that could not be written to the file. They are kept on top of the file's bans until
    /// they are removed or the server restarts.
    unsaved: BanEnds,
    /// Whether the file has changed since it was last read.
    reload_requested: bool,
    /// Whether a reload has added bans since [BanCheck::take_bans_added] was last called.
    bans_added: bool,
}

#[derive(Clone, Debug)]
enum BanFileChange {
    Ban(IpAddr, Ban),
    Unban(IpAddr),
    Clear,
}

impl BanFileChange {
    fn apply(&self, bans: &mut BanEnds) {
        match self {
            BanFileChange::Ban(ip_addr, ban) => add_ban(bans, *ip_addr, ban.until),
            BanFileChange::Unban(ip_addr) => {
                bans.remove(ip_addr);
            }
            BanFileChange::Clear => bans.clear(),
        }
    }
}

impl BanFileState {
    fn change(&mut self, change: BanFileChange) {
        change.apply(&mut self.bans);
        self.unwritten.push(change);
    }

    /// Replaces the bans with the ones just read from the file, keeping the bans that could not
    /// be saved and the changes that have not been written yet.
    fn reloaded(&mut self, mut bans: BanEnds, now: Timestamp) {
        for (ip_addr, until) in &self.unsaved {
            add_ban(&mut bans, *ip_addr, *until);
        }
        for change in &self.unwritten {
            change.apply(&mut bans);
        }
        if bans.iter().any(|(ip_addr, until)| {
            in_force(*until, now)
                && ban_response(&self.bans, *ip_addr, now) == BanCheckResponse::Allowed
        }) {
            self.bans_added = true;
        }
        self.bans = bans;
    }
}

impl FileBanCheck {
    pub async fn new(path: PathBuf) -> Result<Self, anyhow::Error> {
        let bans = read_ban_file(&path).await?;
        let state = Arc::new(Mutex::new(BanFileState {
            bans,
            ..Default::default()
        }));
        let (wake, wake_receiver) = mpsc::unbounded_channel();

        // The folder is watched rather than the file, so that the file stays watched when it is
        // replaced, as /unban and editors that save by renaming a new file over the old one do.
        let file_name = path
            .file_name()
            .ok_or_else(|| anyhow::anyhow!("ban file {} is not a file", path.display()))?
            .to_owned();
        let folder = match path.parent() {
            Some(folder) if !folder.as_os_str().is_empty() => folder.to_owned(),
            _ => PathBuf::from("."),
        };
        let mut watcher = new_debouncer(
            Duration::from_secs(1),
            None,
            BanFileEventHandler {
                path: path.clone(),
                file_name,
                state: state.clone(),
                wake: wake.clone(),
            },
        )?;
        watcher.watch(&folder, RecursiveMode::NonRecursive)?;

        tokio::spawn(run_ban_file_task(path, state.clone(), wake_receiver));
        // Picks up changes made between reading the file and starting to watch it.
        state.lock().reload_requested = true;
        let _ = wake.send(());

        Ok(Self {
            state,
            wake,
            _watcher: watcher,
        })
    }

    fn change(&mut self, change: BanFileChange) {
        self.state.lock().change(change);
        let _ = self.wake.send(());
    }
}

impl BanCheck for FileBanCheck {
    fn check_ip_banned(&mut self, ip_addr: IpAddr) -> BanCheckResponse {
        ban_response(&self.state.lock().bans, ip_addr, Timestamp::now())
    }

    fn ban_ip(&mut self, ip_addr: IpAddr, ban: &Ban) {
        // A ban that lasts no longer than one the address already has would change nothing.
        let covered = self
            .state
            .lock()
            .bans
            .get(&ip_addr)
            .is_some_and(|end| later_end(*end, ban.until) == *end);
        if !covered {
            self.change(BanFileChange::Ban(ip_addr, ban.clone()));
        }
    }

    fn unban_ip(&mut self, ip_addr: IpAddr) {
        self.change(BanFileChange::Unban(ip_addr));
    }

    fn clear_all_bans(&mut self) {
        self.change(BanFileChange::Clear);
    }

    fn take_bans_added(&mut self) -> bool {
        std::mem::take(&mut self.state.lock().bans_added)
    }
}

struct BanFileEventHandler {
    path: PathBuf,
    file_name: OsString,
    state: Arc<Mutex<BanFileState>>,
    wake: UnboundedSender<()>,
}

impl DebounceEventHandler for BanFileEventHandler {
    fn handle_event(&mut self, result: DebounceEventResult) {
        match result {
            Ok(events) => {
                let file_changed = events.iter().any(|event| {
                    !matches!(event.kind, EventKind::Access(_))
                        && event
                            .paths
                            .iter()
                            .any(|path| path.file_name() == Some(&self.file_name))
                });
                if file_changed {
                    self.state.lock().reload_requested = true;
                    let _ = self.wake.send(());
                }
            }
            Err(errors) => {
                for e in errors {
                    warn!(
                        "Error while watching ban file {}, changes to it may be missed: {e}",
                        self.path.display()
                    );
                }
            }
        }
    }
}

/// Writes this server's changes to the ban file and reloads it when it has changed, until the
/// [FileBanCheck] and its watcher are gone.
async fn run_ban_file_task(
    path: PathBuf,
    state: Arc<Mutex<BanFileState>>,
    mut wake: UnboundedReceiver<()>,
) {
    while wake.recv().await.is_some() {
        while wake.try_recv().is_ok() {}
        sync_ban_file(&path, &state).await;
    }
}

async fn sync_ban_file(path: &Path, state: &Mutex<BanFileState>) {
    let (changes, reload) = {
        let mut state = state.lock();
        (
            std::mem::take(&mut state.unwritten),
            std::mem::take(&mut state.reload_requested),
        )
    };
    let lock = if changes.is_empty() {
        None
    } else {
        match BanFileLock::acquire(path).await {
            Ok(lock) => Some(lock),
            Err(e) => {
                warn!(
                    "Could not lock {}, changing the bans without the lock: {e}",
                    lock_path(path).display()
                );
                None
            }
        }
    };
    for change in changes {
        match change {
            BanFileChange::Ban(ip_addr, ban) => {
                if let Err(e) = append_line(path, &ban_line(ip_addr, &ban)).await {
                    warn!(
                        "Could not save the ban of {ip_addr} to {}, it will be lost when the server restarts: {e}",
                        path.display()
                    );
                    add_ban(&mut state.lock().unsaved, ip_addr, ban.until);
                }
            }
            BanFileChange::Unban(ip_addr) => {
                state.lock().unsaved.remove(&ip_addr);
                if let Err(e) = remove_bans_from_file(path, ip_addr).await {
                    warn!(
                        "Could not remove the bans of {ip_addr} from {}, they will come back when it is reloaded: {e}",
                        path.display()
                    );
                }
            }
            BanFileChange::Clear => {
                state.lock().unsaved.clear();
                if let Err(e) = clear_ban_file(path).await {
                    warn!(
                        "Could not clear the bans in {}, they will come back when it is reloaded: {e}",
                        path.display()
                    );
                }
            }
        }
    }
    drop(lock);
    if reload {
        match read_ban_file(path).await {
            Ok(bans) => state.lock().reloaded(bans, Timestamp::now()),
            Err(e) => warn!(
                "Could not read ban file {}, keeping the current bans: {e}",
                path.display()
            ),
        }
    }
}

/// The lock file next to a ban file, such as `ban.txt.lock` for `ban.txt`.
fn lock_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(".lock");
    path.with_file_name(name)
}

/// The lock that servers sharing a ban file hold while they change it, so that no server appends
/// a ban between another server reading the file for /unban and renaming the new file over it.
/// Appends on NFS also need it, as NFS does not append atomically.
///
/// The lock is on a separate file, since /unban replaces the ban file, and since on SMB shares a
/// locked file can't be read or written through any other handle. The lock file is left in place,
/// as removing it would let two servers lock different files.
struct BanFileLock(std::fs::File);

impl BanFileLock {
    /// Waits until the lock is free and takes it.
    async fn acquire(path: &Path) -> Result<Self, tokio::io::Error> {
        let lock_path = lock_path(path);
        tokio::task::spawn_blocking(move || {
            let file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&lock_path)?;
            file.lock()?;
            Ok(Self(file))
        })
        .await
        .map_err(tokio::io::Error::other)?
    }
}

impl Drop for BanFileLock {
    fn drop(&mut self) {
        // Closing the file releases the lock too, but on Windows not always right away.
        let _ = self.0.unlock();
    }
}

/// Formats a time in the ban file, to the second.
fn format_time(time: Timestamp) -> impl Display {
    time.strftime("%Y-%m-%dT%H:%M:%SZ")
}

/// The line of the ban file for a ban. See [FileBanCheck] for its format.
fn ban_line(ip_addr: IpAddr, ban: &Ban) -> String {
    let mut line = ip_addr.to_string();
    if let Some(until) = ban.until {
        let _ = write!(line, " until {}", format_time(until));
    }
    let _ = write!(
        line,
        " # {}, banned by {} at {}",
        ban.player_name,
        ban.banned_by,
        format_time(ban.time)
    );
    line
}

/// Parses a line of the ban file into the address and the time the ban ends. Returns `Ok(None)`
/// for a line that is empty or only a comment, and `Err` for a line that is not a ban.
fn parse_ban_line(line: &str) -> Result<Option<(IpAddr, Option<Timestamp>)>, ()> {
    let ban = line.split('#').next().unwrap_or_default();
    let mut words = ban.split_whitespace();
    let Some(ip_addr) = words.next() else {
        return Ok(None);
    };
    let ip_addr = ip_addr.parse().map_err(|_| ())?;
    let until = match (words.next(), words.next()) {
        (None, _) => None,
        (Some("until"), Some(until)) => Some(until.parse().map_err(|_| ())?),
        _ => return Err(()),
    };
    if words.next().is_some() {
        return Err(());
    }
    Ok(Some((ip_addr, until)))
}

/// Adds a line to the end of the ban file. Appending a short line leaves the rest of the file as
/// it is, so it doesn't undo bans that other servers have just written.
async fn append_line(path: &Path, line: &str) -> Result<(), tokio::io::Error> {
    let mut f = tokio::fs::OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .open(path)
        .await?;
    let mut text = String::new();
    // A file edited by hand may not end with a line break.
    if f.metadata().await?.len() > 0 {
        f.seek(SeekFrom::End(-1)).await?;
        if f.read_u8().await? != b'\n' {
            text.push('\n');
        }
    }
    text.push_str(line);
    text.push('\n');
    f.write_all(text.as_bytes()).await?;
    f.flush().await?;
    Ok(())
}

/// Removes the lines of an address's bans from the ban file. The rest of the file is written to
/// a new file that is then renamed over the ban file, so the ban file is never half written.
async fn remove_bans_from_file(path: &Path, ip_addr: IpAddr) -> Result<(), tokio::io::Error> {
    let text = match tokio::fs::read_to_string(path).await {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let kept: String = text
        .split_inclusive('\n')
        .filter(|line| !matches!(parse_ban_line(line), Ok(Some((ip, _))) if ip == ip_addr))
        .collect();
    if kept.len() == text.len() {
        return Ok(());
    }
    let mut temp_name = OsString::from(".");
    temp_name.push(path.file_name().unwrap_or_default());
    temp_name.push(format!(".{}.tmp", std::process::id()));
    let temp_path = path.with_file_name(temp_name);
    tokio::fs::write(&temp_path, kept).await?;
    if let Err(e) = tokio::fs::rename(&temp_path, path).await {
        let _ = tokio::fs::remove_file(&temp_path).await;
        return Err(e);
    }
    Ok(())
}

/// Empties the ban file. Unlike rewriting it, this leaves no moment where it is half written.
async fn clear_ban_file(path: &Path) -> Result<(), tokio::io::Error> {
    let mut f = tokio::fs::File::create(path).await?;
    f.flush().await?;
    Ok(())
}

/// Reads the bans in the ban file. A missing file has no bans.
async fn read_ban_file(path: &Path) -> Result<BanEnds, tokio::io::Error> {
    let text = match tokio::fs::read_to_string(path).await {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BanEnds::new()),
        Err(e) => return Err(e),
    };
    let mut bans = BanEnds::new();
    for (i, line) in text.lines().enumerate() {
        match parse_ban_line(line) {
            Ok(Some((ip_addr, until))) => add_ban(&mut bans, ip_addr, until),
            Ok(None) => {}
            Err(()) => warn!(
                "Ignoring line {} of ban file {}, as it is not an address followed by an optional \"until <time>\" and \"# comment\": {line}",
                i + 1,
                path.display()
            ),
        }
    }
    Ok(bans)
}

pub trait ExternalBanCheckRequests {
    fn req_ip_banned(&mut self, ip_addr: IpAddr) -> impl Future<Output = bool> + Send + 'static;
    fn req_ban_ip(
        &mut self,
        ip_addr: IpAddr,
        ban: &Ban,
    ) -> impl Future<Output = ()> + Send + 'static;
    fn req_unban_ip(&mut self, ip_addr: IpAddr) -> impl Future<Output = ()> + Send + 'static;

    fn req_clear_all_bans(&mut self) -> impl Future<Output = ()> + Send + 'static;
}
pub struct ExternalBanCheck<E> {
    cache: Arc<Mutex<TtlCache<IpAddr, BanCheckResponse>>>,
    req: E,
}

impl<E: ExternalBanCheckRequests> ExternalBanCheck<E> {
    pub fn new(req: E) -> Self {
        Self {
            cache: Arc::new(Mutex::new(TtlCache::new(Duration::from_secs(10)))),
            req,
        }
    }
}

impl<E: ExternalBanCheckRequests> BanCheck for ExternalBanCheck<E> {
    fn check_ip_banned(&mut self, ip_addr: IpAddr) -> BanCheckResponse {
        {
            let mut handle = self.cache.lock();
            if let Some(res) = handle.cache_get(&ip_addr) {
                return *res;
            } else {
                handle.cache_set(ip_addr, BanCheckResponse::Pending);
            }
        }

        let req = self.req.req_ip_banned(ip_addr);
        let cache = self.cache.clone();
        tokio::spawn(async move {
            let res = req.await;
            let mut handle = cache.lock();
            handle.cache_set(
                ip_addr,
                if res {
                    BanCheckResponse::Banned
                } else {
                    BanCheckResponse::Allowed
                },
            );
        });

        BanCheckResponse::Pending
    }

    fn ban_ip(&mut self, ip_addr: IpAddr, ban: &Ban) {
        self.cache
            .lock()
            .cache_set(ip_addr, BanCheckResponse::Banned);
        let req = self.req.req_ban_ip(ip_addr, ban);

        tokio::spawn(req);
    }

    fn unban_ip(&mut self, ip_addr: IpAddr) {
        self.cache
            .lock()
            .cache_set(ip_addr, BanCheckResponse::Allowed);
        let req = self.req.req_unban_ip(ip_addr);

        tokio::spawn(req);
    }

    fn clear_all_bans(&mut self) {
        self.cache.lock().cache_clear();
        let req = self.req.req_clear_all_bans();

        tokio::spawn(req);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn time(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    fn ends(bans: &[(&str, Option<&str>)]) -> BanEnds {
        bans.iter()
            .map(|(ip_addr, until)| (ip(ip_addr), until.map(time)))
            .collect()
    }

    /// A ban of a player called Cheater, made by Admin in December 2026.
    fn ban(until: Option<&str>) -> Ban {
        Ban {
            player_name: "Cheater".to_owned(),
            banned_by: "Admin".to_owned(),
            time: time("2026-12-08T14:03:00.123Z"),
            until: until.map(time),
        }
    }

    const FUTURE: &str = "2099-01-01T00:00:00Z";
    const PAST: &str = "2000-01-01T00:00:00Z";

    /// An empty folder for one test, removed when it is dropped.
    struct TestFolder(PathBuf);

    impl TestFolder {
        fn new() -> Self {
            static COUNTER: AtomicU32 = AtomicU32::new(0);
            let path = std::env::temp_dir().join(format!(
                "hqm-ban-test-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn file(&self) -> PathBuf {
            self.0.join("ban.txt")
        }

        /// The names of the files in the folder.
        fn files(&self) -> Vec<String> {
            let mut files: Vec<_> = std::fs::read_dir(&self.0)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            files.sort();
            files
        }
    }

    impl Drop for TestFolder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Waits until `done` returns true, and panics if that takes more than 10 seconds.
    async fn eventually(what: &str, mut done: impl FnMut() -> bool) {
        for _ in 0..200 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("timed out waiting until {what}");
    }

    fn file_text(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap_or_default()
    }

    #[test]
    fn ban_lines_are_parsed() {
        assert_eq!(parse_ban_line(""), Ok(None));
        assert_eq!(parse_ban_line("  # Just a comment"), Ok(None));
        assert_eq!(parse_ban_line("1.1.1.1"), Ok(Some((ip("1.1.1.1"), None))));
        assert_eq!(
            parse_ban_line("::1 # Name, with # in it"),
            Ok(Some((ip("::1"), None)))
        );
        assert_eq!(
            parse_ban_line("1.1.1.1 until 2099-01-01T00:00:00Z # Name\r\n"),
            Ok(Some((ip("1.1.1.1"), Some(time(FUTURE)))))
        );
        assert_eq!(parse_ban_line("Cheaters"), Err(()));
        assert_eq!(parse_ban_line("1.1.1.1 until"), Err(()));
        assert_eq!(parse_ban_line("1.1.1.1 until tomorrow"), Err(()));
        assert_eq!(parse_ban_line("1.1.1.1 Name"), Err(()));
    }

    #[test]
    fn ban_lines_say_who_and_when_and_are_read_back() {
        let line = ban_line(ip("1.1.1.1"), &ban(Some(FUTURE)));
        assert_eq!(
            line,
            "1.1.1.1 until 2099-01-01T00:00:00Z # Cheater, banned by Admin at 2026-12-08T14:03:00Z"
        );
        assert_eq!(
            parse_ban_line(&line),
            Ok(Some((ip("1.1.1.1"), Some(time(FUTURE)))))
        );
        assert_eq!(
            ban_line(ip("::1"), &ban(None)),
            "::1 # Cheater, banned by Admin at 2026-12-08T14:03:00Z"
        );
    }

    #[test]
    fn expired_bans_are_not_in_force_and_the_latest_end_wins() {
        let mut bans = InMemoryBanCheck::new();
        bans.ban_ip(ip("1.1.1.1"), &ban(Some(PAST)));
        assert_eq!(
            bans.check_ip_banned(ip("1.1.1.1")),
            BanCheckResponse::Allowed
        );
        bans.ban_ip(ip("1.1.1.1"), &ban(Some(FUTURE)));
        bans.ban_ip(ip("1.1.1.1"), &ban(Some(PAST)));
        assert_eq!(
            bans.check_ip_banned(ip("1.1.1.1")),
            BanCheckResponse::Banned
        );
        bans.unban_ip(ip("1.1.1.1"));
        assert_eq!(
            bans.check_ip_banned(ip("1.1.1.1")),
            BanCheckResponse::Allowed
        );
    }

    #[test]
    fn reload_keeps_unwritten_changes_and_unsaved_bans() {
        let now = Timestamp::now();
        let mut state = BanFileState::default();
        state.change(BanFileChange::Ban(ip("1.1.1.1"), ban(None)));
        state.unsaved.insert(ip("2.2.2.2"), None);
        state.reloaded(ends(&[("3.3.3.3", None), ("4.4.4.4", None)]), now);
        assert_eq!(
            state.bans,
            ends(&[
                ("1.1.1.1", None),
                ("2.2.2.2", None),
                ("3.3.3.3", None),
                ("4.4.4.4", None)
            ])
        );

        state.change(BanFileChange::Unban(ip("4.4.4.4")));
        state.reloaded(ends(&[("3.3.3.3", None), ("4.4.4.4", None)]), now);
        assert!(!state.bans.contains_key(&ip("4.4.4.4")));

        state.change(BanFileChange::Clear);
        state.change(BanFileChange::Ban(ip("5.5.5.5"), ban(None)));
        state.reloaded(ends(&[("3.3.3.3", None)]), now);
        assert_eq!(state.bans, ends(&[("5.5.5.5", None)]));
    }

    #[test]
    fn only_reloads_that_add_bans_in_force_are_reported() {
        let now = Timestamp::now();
        let mut state = BanFileState::default();
        state.reloaded(ends(&[("1.1.1.1", None), ("2.2.2.2", None)]), now);
        assert!(std::mem::take(&mut state.bans_added));
        state.reloaded(ends(&[("1.1.1.1", None)]), now);
        assert!(!state.bans_added);
        state.reloaded(ends(&[("1.1.1.1", None), ("3.3.3.3", Some(PAST))]), now);
        assert!(!state.bans_added);
        // Bans made on this server are not reported when the file catches up with them.
        state.change(BanFileChange::Ban(ip("4.4.4.4"), ban(None)));
        state.unwritten.clear();
        state.reloaded(ends(&[("1.1.1.1", None), ("4.4.4.4", None)]), now);
        assert!(!state.bans_added);
    }

    #[tokio::test]
    async fn bans_are_appended_and_other_lines_kept() {
        let folder = TestFolder::new();
        let path = folder.file();
        std::fs::write(&path, "# Cheaters\n1.1.1.1").unwrap();
        let mut bans = FileBanCheck::new(path.clone()).await.unwrap();
        assert_eq!(
            bans.check_ip_banned(ip("1.1.1.1")),
            BanCheckResponse::Banned
        );

        bans.ban_ip(ip("2.2.2.2"), &ban(Some(FUTURE)));
        bans.ban_ip(ip("::1"), &ban(None));
        // Already banned for longer, so nothing is written.
        bans.ban_ip(ip("::1"), &ban(Some(FUTURE)));
        assert_eq!(
            bans.check_ip_banned(ip("2.2.2.2")),
            BanCheckResponse::Banned
        );
        let expected = "# Cheaters\n1.1.1.1\n\
            2.2.2.2 until 2099-01-01T00:00:00Z # Cheater, banned by Admin at 2026-12-08T14:03:00Z\n\
            ::1 # Cheater, banned by Admin at 2026-12-08T14:03:00Z\n";
        eventually("both bans are written", || file_text(&path) == expected).await;
    }

    #[tokio::test]
    async fn unbanning_removes_only_that_addresss_lines() {
        let folder = TestFolder::new();
        let path = folder.file();
        std::fs::write(
            &path,
            "# Cheaters\r\n1.1.1.1 # First time\r\n2.2.2.2\r\n1.1.1.1 until 2099-01-01T00:00:00Z\r\n",
        )
        .unwrap();
        let mut bans = FileBanCheck::new(path.clone()).await.unwrap();
        bans.unban_ip(ip("1.1.1.1"));
        assert_eq!(
            bans.check_ip_banned(ip("1.1.1.1")),
            BanCheckResponse::Allowed
        );
        eventually("the bans are removed", || {
            file_text(&path) == "# Cheaters\r\n2.2.2.2\r\n"
        })
        .await;
        assert_eq!(folder.files(), ["ban.txt", "ban.txt.lock"]);

        // The rewritten file is still watched.
        std::fs::write(&path, "3.3.3.3\n").unwrap();
        eventually("the file is reloaded", || {
            bans.check_ip_banned(ip("3.3.3.3")) == BanCheckResponse::Banned
        })
        .await;
    }

    #[tokio::test]
    async fn changes_wait_while_another_server_holds_the_lock() {
        let folder = TestFolder::new();
        let path = folder.file();
        let mut bans = FileBanCheck::new(path.clone()).await.unwrap();
        let other_server = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(lock_path(&path))
            .unwrap();
        other_server.lock().unwrap();

        bans.ban_ip(ip("1.1.1.1"), &ban(None));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(file_text(&path), "");
        // The ban is in force while it waits to be written.
        assert_eq!(
            bans.check_ip_banned(ip("1.1.1.1")),
            BanCheckResponse::Banned
        );

        other_server.unlock().unwrap();
        eventually("the ban is written", || !file_text(&path).is_empty()).await;
    }

    #[tokio::test]
    async fn expired_bans_in_the_file_let_players_in() {
        let folder = TestFolder::new();
        let path = folder.file();
        std::fs::write(
            &path,
            format!("1.1.1.1 until {PAST}\n2.2.2.2 until {FUTURE}\n"),
        )
        .unwrap();
        let mut bans = FileBanCheck::new(path.clone()).await.unwrap();
        assert_eq!(
            bans.check_ip_banned(ip("1.1.1.1")),
            BanCheckResponse::Allowed
        );
        assert_eq!(
            bans.check_ip_banned(ip("2.2.2.2")),
            BanCheckResponse::Banned
        );
    }

    #[tokio::test]
    async fn clearing_empties_the_file() {
        let folder = TestFolder::new();
        let path = folder.file();
        std::fs::write(&path, "1.1.1.1\n").unwrap();
        let mut bans = FileBanCheck::new(path.clone()).await.unwrap();
        bans.clear_all_bans();
        assert_eq!(
            bans.check_ip_banned(ip("1.1.1.1")),
            BanCheckResponse::Allowed
        );
        eventually("the file is empty", || file_text(&path).is_empty()).await;
    }

    #[tokio::test]
    async fn a_missing_file_has_no_bans_and_is_created_by_a_ban() {
        let folder = TestFolder::new();
        let path = folder.file();
        let mut bans = FileBanCheck::new(path.clone()).await.unwrap();
        assert!(!path.exists());
        bans.ban_ip(ip("1.1.1.1"), &ban(None));
        eventually("the ban is written", || {
            file_text(&path) == "1.1.1.1 # Cheater, banned by Admin at 2026-12-08T14:03:00Z\n"
        })
        .await;
    }

    #[tokio::test]
    async fn servers_sharing_a_file_see_and_keep_each_others_bans() {
        let folder = TestFolder::new();
        let path = folder.file();
        let mut a = FileBanCheck::new(path.clone()).await.unwrap();
        let mut b = FileBanCheck::new(path.clone()).await.unwrap();

        a.ban_ip(ip("1.1.1.1"), &ban(None));
        b.ban_ip(ip("2.2.2.2"), &ban(None));
        eventually("each server sees the other's ban", || {
            a.check_ip_banned(ip("2.2.2.2")) == BanCheckResponse::Banned
                && b.check_ip_banned(ip("1.1.1.1")) == BanCheckResponse::Banned
        })
        .await;
        assert_eq!(
            read_ban_file(&path).await.unwrap(),
            ends(&[("1.1.1.1", None), ("2.2.2.2", None)])
        );
        assert!(a.take_bans_added());
        assert!(b.take_bans_added());

        a.unban_ip(ip("2.2.2.2"));
        eventually("the other server sees the unban", || {
            b.check_ip_banned(ip("2.2.2.2")) == BanCheckResponse::Allowed
        })
        .await;
    }

    #[tokio::test]
    async fn a_file_replaced_by_an_editor_is_reloaded() {
        let folder = TestFolder::new();
        let path = folder.file();
        std::fs::write(&path, "1.1.1.1\n").unwrap();
        let mut bans = FileBanCheck::new(path.clone()).await.unwrap();

        for (i, banned) in ["2.2.2.2", "3.3.3.3"].into_iter().enumerate() {
            let new_file = folder.0.join(format!("ban.txt.new{i}"));
            std::fs::write(&new_file, format!("{banned}\n")).unwrap();
            std::fs::rename(&new_file, &path).unwrap();
            eventually("the replaced file is reloaded", || {
                bans.check_ip_banned(ip(banned)) == BanCheckResponse::Banned
            })
            .await;
            assert_eq!(
                bans.check_ip_banned(ip("1.1.1.1")),
                BanCheckResponse::Allowed
            );
        }
        assert!(bans.take_bans_added());
    }
}
