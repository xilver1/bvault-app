//! The life of a staged export. They are throwaway, but a phone can take hours
//! to copy one, pausing and resuming, so they expire by disuse and not by age.

use std::fs::File;
use std::path::Path;
use std::time::{Duration, SystemTime};

use tracing::{info, warn};

/// Records who an export belongs to. Its modification time doubles as the last
/// time the export was used.
pub const OWNER: &str = "owner";

/// Note that the export is being used. Failing only means expiring sooner.
pub fn touch(dir: &Path) {
    let owner = File::options().write(true).open(dir.join(OWNER));
    if let Err(e) = owner.and_then(|f| f.set_modified(SystemTime::now())) {
        warn!(path = %dir.display(), error = %e, "failed to renew export");
    }
}

/// Drop the exports nobody has used for `ttl`.
pub async fn sweep(root: &Path, ttl: Duration) -> std::io::Result<()> {
    let now = SystemTime::now();
    let mut entries = tokio::fs::read_dir(root).await?;
    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        let dir = entry.metadata().await?;
        if !dir.is_dir() {
            continue;
        }
        // Without an owner it is still being built, or its build died.
        let used = match tokio::fs::metadata(path.join(OWNER)).await {
            Ok(owner) => owner.modified(),
            Err(_) => dir.modified(),
        };
        let idle = used.ok().and_then(|used| now.duration_since(used).ok());
        if idle.is_some_and(|idle| idle > ttl) {
            match tokio::fs::remove_dir_all(&path).await {
                Ok(()) => info!(path = %path.display(), "swept stale export"),
                Err(e) => warn!(path = %path.display(), error = %e, "failed to sweep export"),
            }
        }
    }
    Ok(())
}
