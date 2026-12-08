use cached::{Cached, TtlCache};
use notify_debouncer_full::notify::{EventKind, RecommendedWatcher, RecursiveMode};
use notify_debouncer_full::{
    DebounceEventHandler, DebounceEventResult, Debouncer, RecommendedCache, new_debouncer,
};
use parking_lot::Mutex;
use std::collections::HashSet;
use std::ffi::OsString;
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

pub trait BanCheck {
    fn check_ip_banned(&mut self, ip_addr: IpAddr) -> BanCheckResponse;
    fn ban_ip(&mut self, ip_addr: IpAddr);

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

    fn ban_ip(&mut self, ip_addr: IpAddr) {
        self.as_mut().ban_ip(ip_addr)
    }

    fn clear_all_bans(&mut self) {
        self.as_mut().clear_all_bans();
    }

    fn take_bans_added(&mut self) -> bool {
        self.as_mut().take_bans_added()
    }
}

pub struct InMemoryBanCheck {
    bans: HashSet<IpAddr>,
}

impl Default for InMemoryBanCheck {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryBanCheck {
    pub fn new() -> Self {
        Self {
            bans: HashSet::new(),
        }
    }
}

impl BanCheck for InMemoryBanCheck {
    fn check_ip_banned(&mut self, ip_addr: IpAddr) -> BanCheckResponse {
        if self.bans.contains(&ip_addr) {
            BanCheckResponse::Banned
        } else {
            BanCheckResponse::Allowed
        }
    }

    fn ban_ip(&mut self, ip_addr: IpAddr) {
        self.bans.insert(ip_addr);
    }

    fn clear_all_bans(&mut self) {
        self.bans.clear();
    }
}

/// Bans kept in a text file with one address per line, which several servers can share.
///
/// A ban is appended to the file and /clearbans empties it, so the file is never left half
/// written, and servers sharing it don't overwrite each other's bans. Lines that are not an
/// address, such as comments, are skipped and kept. The file is reloaded when it changes, whether
/// another server or someone editing it changed it.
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
    bans: HashSet<IpAddr>,
    /// Changes made on this server that have not been written to the file yet, oldest first.
    unwritten: Vec<BanFileChange>,
    /// Bans that could not be written to the file. They are kept on top of the file's bans until
    /// the bans are cleared or the server restarts.
    unsaved: HashSet<IpAddr>,
    /// Whether the file has changed since it was last read.
    reload_requested: bool,
    /// Whether a reload has added bans since [BanCheck::take_bans_added] was last called.
    bans_added: bool,
}

#[derive(Copy, Clone, Debug)]
enum BanFileChange {
    Ban(IpAddr),
    Clear,
}

impl BanFileChange {
    fn apply(self, bans: &mut HashSet<IpAddr>) {
        match self {
            BanFileChange::Ban(ip_addr) => {
                bans.insert(ip_addr);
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
    fn reloaded(&mut self, mut bans: HashSet<IpAddr>) {
        bans.extend(&self.unsaved);
        for change in &self.unwritten {
            change.apply(&mut bans);
        }
        if !bans.is_subset(&self.bans) {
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
        // replaced, as editors that save by renaming a new file over the old one do.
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
        if self.state.lock().bans.contains(&ip_addr) {
            BanCheckResponse::Banned
        } else {
            BanCheckResponse::Allowed
        }
    }

    fn ban_ip(&mut self, ip_addr: IpAddr) {
        if !self.state.lock().bans.contains(&ip_addr) {
            self.change(BanFileChange::Ban(ip_addr));
        }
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
    for change in changes {
        match change {
            BanFileChange::Ban(ip_addr) => {
                if let Err(e) = append_ban(path, ip_addr).await {
                    warn!(
                        "Could not save the ban of {ip_addr} to {}, it will be lost when the server restarts: {e}",
                        path.display()
                    );
                    state.lock().unsaved.insert(ip_addr);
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
    if reload {
        match read_ban_file(path).await {
            Ok(bans) => state.lock().reloaded(bans),
            Err(e) => warn!(
                "Could not read ban file {}, keeping the current bans: {e}",
                path.display()
            ),
        }
    }
}

/// Adds a ban to the end of the ban file. Appending a short line leaves the rest of the file as
/// it is, so it doesn't undo bans that other servers have just written.
async fn append_ban(path: &Path, ip_addr: IpAddr) -> Result<(), tokio::io::Error> {
    let mut f = tokio::fs::OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .open(path)
        .await?;
    let mut line = String::new();
    // A file edited by hand may not end with a line break.
    if f.metadata().await?.len() > 0 {
        f.seek(SeekFrom::End(-1)).await?;
        if f.read_u8().await? != b'\n' {
            line.push('\n');
        }
    }
    line.push_str(&format!("{ip_addr}\n"));
    f.write_all(line.as_bytes()).await?;
    f.flush().await?;
    Ok(())
}

/// Empties the ban file. Unlike rewriting it, this leaves no moment where it is half written.
async fn clear_ban_file(path: &Path) -> Result<(), tokio::io::Error> {
    let mut f = tokio::fs::File::create(path).await?;
    f.flush().await?;
    Ok(())
}

/// Reads the bans in the ban file. A missing file has no bans.
async fn read_ban_file(path: &Path) -> Result<HashSet<IpAddr>, tokio::io::Error> {
    let s = match tokio::fs::read_to_string(path).await {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(HashSet::new()),
        Err(e) => return Err(e),
    };
    Ok(s.lines()
        .filter_map(|line| line.parse::<IpAddr>().ok())
        .collect())
}

pub trait ExternalBanCheckRequests {
    fn req_ip_banned(&mut self, ip_addr: IpAddr) -> impl Future<Output = bool> + Send + 'static;
    fn req_ban_ip(&mut self, ip_addr: IpAddr) -> impl Future<Output = ()> + Send + 'static;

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

    fn ban_ip(&mut self, ip_addr: IpAddr) {
        self.cache
            .lock()
            .cache_set(ip_addr, BanCheckResponse::Banned);
        let req = self.req.req_ban_ip(ip_addr);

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

    fn set(ips: &[&str]) -> HashSet<IpAddr> {
        ips.iter().map(|s| ip(s)).collect()
    }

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
    fn reload_keeps_unwritten_changes_and_unsaved_bans() {
        let mut state = BanFileState::default();
        state.change(BanFileChange::Ban(ip("1.1.1.1")));
        state.unsaved.insert(ip("2.2.2.2"));
        state.reloaded(set(&["3.3.3.3"]));
        assert_eq!(state.bans, set(&["1.1.1.1", "2.2.2.2", "3.3.3.3"]));

        state.change(BanFileChange::Clear);
        state.change(BanFileChange::Ban(ip("4.4.4.4")));
        state.reloaded(set(&["3.3.3.3"]));
        assert_eq!(state.bans, set(&["4.4.4.4"]));
    }

    #[test]
    fn only_reloads_that_add_bans_are_reported() {
        let mut state = BanFileState::default();
        state.reloaded(set(&["1.1.1.1", "2.2.2.2"]));
        assert!(std::mem::take(&mut state.bans_added));
        state.reloaded(set(&["1.1.1.1"]));
        assert!(!state.bans_added);
        // Bans made on this server are not reported when the file catches up with them.
        state.change(BanFileChange::Ban(ip("3.3.3.3")));
        state.unwritten.clear();
        state.reloaded(set(&["1.1.1.1", "3.3.3.3"]));
        assert!(!state.bans_added);
    }

    #[tokio::test]
    async fn bans_are_appended_and_other_lines_kept() {
        let folder = TestFolder::new();
        let path = folder.file();
        std::fs::write(&path, "# Cheater\n1.1.1.1").unwrap();
        let mut bans = FileBanCheck::new(path.clone()).await.unwrap();
        assert_eq!(
            bans.check_ip_banned(ip("1.1.1.1")),
            BanCheckResponse::Banned
        );

        bans.ban_ip(ip("2.2.2.2"));
        bans.ban_ip(ip("::1"));
        assert_eq!(
            bans.check_ip_banned(ip("2.2.2.2")),
            BanCheckResponse::Banned
        );
        eventually("both bans are written", || {
            file_text(&path) == "# Cheater\n1.1.1.1\n2.2.2.2\n::1\n"
        })
        .await;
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
        bans.ban_ip(ip("1.1.1.1"));
        eventually("the ban is written", || file_text(&path) == "1.1.1.1\n").await;
    }

    #[tokio::test]
    async fn servers_sharing_a_file_see_and_keep_each_others_bans() {
        let folder = TestFolder::new();
        let path = folder.file();
        let mut a = FileBanCheck::new(path.clone()).await.unwrap();
        let mut b = FileBanCheck::new(path.clone()).await.unwrap();

        a.ban_ip(ip("1.1.1.1"));
        b.ban_ip(ip("2.2.2.2"));
        eventually("each server sees the other's ban", || {
            a.check_ip_banned(ip("2.2.2.2")) == BanCheckResponse::Banned
                && b.check_ip_banned(ip("1.1.1.1")) == BanCheckResponse::Banned
        })
        .await;
        assert_eq!(
            read_ban_file(&path).await.unwrap(),
            set(&["1.1.1.1", "2.2.2.2"])
        );
        assert!(a.take_bans_added());
        assert!(b.take_bans_added());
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
