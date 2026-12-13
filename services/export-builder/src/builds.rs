//! Exports being prepared in the background. A big library takes minutes, more
//! than a request may last, so the client asks how it is going instead.
//!
//! Only in memory: a finished export is on disk, and one that was cut short by
//! a restart is gone, which is what its owner is told (404) to ask for it again.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde::Serialize;
use uuid::Uuid;

#[derive(Clone, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Progress {
    Building { done: usize, total: usize },
    Failed,
}

#[derive(Clone, Default)]
pub struct Builds(Arc<Mutex<HashMap<Uuid, (Uuid, Progress)>>>);

impl Builds {
    fn lock(&self) -> MutexGuard<'_, HashMap<Uuid, (Uuid, Progress)>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn set(&self, export: Uuid, owner: Uuid, progress: Progress) {
        self.lock().insert(export, (owner, progress));
    }

    /// Its files are in place: from now on they say it all.
    pub fn finish(&self, export: Uuid) {
        self.lock().remove(&export);
    }

    pub fn get(&self, export: Uuid, owner: Uuid) -> Option<Progress> {
        let builds = self.lock();
        let (of, progress) = builds.get(&export)?;
        (*of == owner).then(|| progress.clone())
    }
}
