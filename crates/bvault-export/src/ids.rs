//! Track ids, stable from one export to the next.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::{Error, Result};

/// An id for every hash: the one it already has in `known`, or the next free
/// one, in hash order.
///
/// A track's analysis files live at a path derived from its id, so keeping ids
/// is what lets an export add a playlist without rewriting the files of the
/// tracks already on the stick. New ids start past every known one, including
/// those of tracks that have left: their old files may still be there.
pub fn assign_ids(
    hashes: &BTreeSet<String>,
    known: &HashMap<String, u32>,
) -> Result<BTreeMap<String, u32>> {
    let mut owners = HashMap::new();
    for (hash, id) in known {
        if *id == 0 {
            return Err(Error::TrackIds(format!("{hash} has id 0")));
        }
        if let Some(other) = owners.insert(id, hash) {
            return Err(Error::TrackIds(format!("{other} and {hash} share id {id}")));
        }
    }

    let mut last = known.values().copied().max().unwrap_or(0);
    let mut ids = BTreeMap::new();
    for hash in hashes {
        let id = match known.get(hash) {
            Some(id) => *id,
            None => {
                last = last
                    .checked_add(1)
                    .ok_or_else(|| Error::TrackIds("no ids left".into()))?;
                last
            }
        };
        ids.insert(hash.clone(), id);
    }
    Ok(ids)
}
