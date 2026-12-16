//! Reading back an `export.pdb`: which tracks and playlists a USB holds.
//!
//! The counterpart of [`crate::pdb`], for sticks whose content isn't recorded
//! anywhere else. It also reads the databases rekordbox writes, which is why it
//! honours what our own writer never produces: deleted rows and folders.
//!
//! The bytes come from a stick a client plugged in, so nothing in them is
//! trusted: every access is checked and damage is an error, never a panic.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::error::{Error, Result};
use crate::kept::{self, KeptLinks, KeptTrack};
use crate::page::{PageType, HEAP_START, PAGE_SIZE, ROWS_PER_GROUP, ROW_GROUP_SIZE};

/// What an `export.pdb` says is on the stick.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PdbContent {
    pub tracks: Vec<PdbTrack>,
    /// Without folders, in the order the player lists them.
    pub playlists: Vec<PdbPlaylist>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PdbTrack {
    pub id: u32,
    /// As stored, e.g. `/Contents/ab12cd34ef56ab78.mp3`.
    pub path: String,
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PdbPlaylist {
    pub id: u32,
    pub name: String,
    /// In playlist order.
    pub track_ids: Vec<u32>,
}

/// Offsets inside a track row (see `PdbBuilder::build_track_row`).
const TRACK_ID: usize = 0x48;
const TRACK_STRINGS: usize = 0x5E;
const TITLE: usize = 17;
const FILE_PATH: usize = 20;

/// Page flag set on index pages, which hold no rows.
const NOT_DATA: u8 = 0x40;

pub fn read_pdb(data: &[u8]) -> Result<PdbContent> {
    let header = data.get(..PAGE_SIZE).ok_or_else(|| damaged("too short"))?;
    if u32_at(header, 4)? as usize != PAGE_SIZE {
        return Err(damaged("not an export.pdb"));
    }

    let mut tracks = Vec::new();
    for row in rows(data, PageType::Tracks)? {
        tracks.push(PdbTrack {
            id: u32_at(row, TRACK_ID)?,
            path: track_string(row, FILE_PATH)?,
            title: track_string(row, TITLE)?,
        });
    }
    tracks.sort_by_key(|t| t.id);

    // Entries carry their position, and their rows need not be in that order.
    let mut entries: BTreeMap<u32, Vec<(u32, u32)>> = BTreeMap::new();
    for row in rows(data, PageType::PlaylistEntries)? {
        let (position, track, playlist) = (u32_at(row, 0)?, u32_at(row, 4)?, u32_at(row, 8)?);
        entries.entry(playlist).or_default().push((position, track));
    }

    let mut playlists = Vec::new();
    for row in rows(data, PageType::PlaylistTree)? {
        let (sort_order, id, is_folder) = (u32_at(row, 8)?, u32_at(row, 12)?, u32_at(row, 16)?);
        if is_folder != 0 {
            continue;
        }
        let mut members = entries.remove(&id).unwrap_or_default();
        members.sort_unstable();
        playlists.push((
            sort_order,
            PdbPlaylist {
                id,
                name: string_at(row, 20)?,
                track_ids: members.into_iter().map(|(_, track)| track).collect(),
            },
        ));
    }
    playlists.sort_by_key(|(order, p)| (*order, p.id));

    Ok(PdbContent {
        tracks,
        playlists: playlists.into_iter().map(|(_, p)| p).collect(),
    })
}

/// Every track of the stick, each as it is in its row, to be written again as
/// it was (see [`crate::kept`]).
pub fn read_kept(data: &[u8]) -> Result<Vec<KeptTrack>> {
    read_pdb(data)?; // the header, and that the tables read at all
    let names = |table, at: fn(&[u8]) -> Result<(u32, usize)>| -> Result<HashMap<u32, String>> {
        rows(data, table)?
            .into_iter()
            .map(|row| {
                let (id, name_at) = at(row)?;
                Ok((id, string_at(row, name_at)?))
            })
            .collect()
    };
    let artists = names(PageType::Artists, |row| {
        let far = u16_at(row, 0)? == 0x64;
        let name_at = if far {
            u16_at(row, 0x0A)? as usize
        } else {
            *row.get(9)
                .ok_or_else(|| damaged("an artist is cut short"))? as usize
        };
        Ok((u32_at(row, 4)?, name_at))
    })?;
    let genres = names(PageType::Genres, |row| Ok((u32_at(row, 0)?, 4)))?;
    let labels = names(PageType::Labels, |row| Ok((u32_at(row, 0)?, 4)))?;
    let keys = names(PageType::Keys, |row| Ok((u32_at(row, 0)?, 8)))?;
    let artwork = names(PageType::Artwork, |row| Ok((u32_at(row, 0)?, 4)))?;
    let mut albums = HashMap::new();
    for row in rows(data, PageType::Albums)? {
        let far = u16_at(row, 0)? == 0x84;
        let name_at = if far {
            u16_at(row, 0x16)? as usize
        } else {
            *row.get(0x15)
                .ok_or_else(|| damaged("an album is cut short"))? as usize
        };
        albums.insert(
            u32_at(row, 0x0C)?,
            (string_at(row, name_at)?, u32_at(row, 0x08)?),
        );
    }

    let name = |table: &HashMap<u32, String>, id: u32| table.get(&id).cloned().unwrap_or_default();
    let mut kept = Vec::new();
    for row in rows(data, PageType::Tracks)? {
        let fixed = row
            .get(..kept::FIXED)
            .ok_or_else(|| damaged("a track is cut short"))?
            .to_vec();
        let link = |at| u32_at(row, at);
        let mut strings = Vec::with_capacity(kept::STRINGS);
        for i in 0..kept::STRINGS {
            let at = u16_at(row, kept::FIXED + i * 2)? as usize;
            let len = string_len(row, at)?;
            strings.push(
                row.get(at..at + len)
                    .ok_or_else(|| damaged("a text is cut short"))?
                    .to_vec(),
            );
        }
        kept.push(KeptTrack {
            id: link(kept::link::ID)?,
            path: track_string(row, kept::string::FILE_PATH)?,
            title: track_string(row, kept::string::TITLE)?,
            analyze_path: track_string(row, kept::string::ANALYZE_PATH)?,
            links: KeptLinks {
                artist: name(&artists, link(kept::link::ARTIST)?),
                composer: name(&artists, link(kept::link::COMPOSER)?),
                original_artist: name(&artists, link(kept::link::ORIGINAL_ARTIST)?),
                remixer: name(&artists, link(kept::link::REMIXER)?),
                album: albums
                    .get(&link(kept::link::ALBUM)?)
                    .map(|(album, artist)| (album.clone(), name(&artists, *artist))),
                genre: name(&genres, link(kept::link::GENRE)?),
                label: name(&labels, link(kept::link::LABEL)?),
                key: name(&keys, link(kept::link::KEY)?),
                artwork: name(&artwork, link(kept::link::ARTWORK)?),
            },
            fixed,
            strings,
        });
    }
    kept.sort_by_key(|t| t.id);
    Ok(kept)
}

/// The bytes a DeviceSQL string takes, its header included.
fn string_len(row: &[u8], at: usize) -> Result<usize> {
    let flag = *row.get(at).ok_or_else(|| damaged("a text is cut short"))?;
    let len = if flag & 1 == 1 {
        (flag >> 1) as usize
    } else {
        u16_at(row, at + 1)? as usize
    };
    if len == 0 {
        return Err(damaged("a text has no length"));
    }
    Ok(len)
}

/// Every row present in a table. Each slice starts at the row and runs to the
/// end of its page: rows don't record their own length.
fn rows(data: &[u8], table: PageType) -> Result<Vec<&[u8]>> {
    let Some((first, last)) = table_pages(data, table)? else {
        return Ok(Vec::new());
    };

    let mut rows = Vec::new();
    let mut seen = HashSet::new();
    let mut index = first;
    loop {
        if !seen.insert(index) {
            return Err(damaged("its pages form a loop"));
        }
        let page = (index as usize)
            .checked_mul(PAGE_SIZE)
            .and_then(|start| data.get(start..start.checked_add(PAGE_SIZE)?))
            .ok_or_else(|| damaged("a page is missing"))?;
        if page[0x1B] & NOT_DATA == 0 {
            page_rows(page, &mut rows)?;
        }
        if index == last {
            return Ok(rows);
        }
        index = u32_at(page, 0x0C)?;
    }
}

/// First and last page of a table, from the file header.
fn table_pages(data: &[u8], table: PageType) -> Result<Option<(u32, u32)>> {
    let header = &data[..PAGE_SIZE];
    let count = u32_at(header, 8)? as usize;
    for i in 0..count.min((PAGE_SIZE - 28) / 16) {
        let pointer = 28 + i * 16;
        if u32_at(header, pointer)? == table as u32 {
            return Ok(Some((
                u32_at(header, pointer + 8)?,
                u32_at(header, pointer + 12)?,
            )));
        }
    }
    Ok(None)
}

/// Row offsets grow backwards from the end of the page, in groups of 16 with a
/// bitmask of the rows that haven't been deleted.
fn page_rows<'a>(page: &'a [u8], rows: &mut Vec<&'a [u8]>) -> Result<()> {
    let allocated = (u16_at(page, 0x18)? & 0x1FFF) as usize;
    for group in 0..allocated.div_ceil(ROWS_PER_GROUP) {
        let start = PAGE_SIZE
            .checked_sub((group + 1) * ROW_GROUP_SIZE)
            .filter(|start| *start >= HEAP_START)
            .ok_or_else(|| damaged("a page claims more rows than fit"))?;
        let present = u16_at(page, start + 32)?;
        for i in (0..ROWS_PER_GROUP).filter(|i| present & (1 << i) != 0) {
            let offset = u16_at(page, start + (ROWS_PER_GROUP - 1 - i) * 2)? as usize;
            let row = page
                .get(HEAP_START + offset..)
                .ok_or_else(|| damaged("a row is out of its page"))?;
            rows.push(row);
        }
    }
    Ok(())
}

fn track_string(row: &[u8], index: usize) -> Result<String> {
    string_at(row, u16_at(row, TRACK_STRINGS + index * 2)? as usize)
}

/// Decode a DeviceSQL string (see [`crate::string`]).
fn string_at(row: &[u8], at: usize) -> Result<String> {
    let cut = || damaged("a text is cut short");
    let flag = *row.get(at).ok_or_else(cut)?;
    if flag & 1 == 1 {
        let text = row.get(at + 1..at + (flag >> 1) as usize).unwrap_or(&[]);
        return Ok(String::from_utf8_lossy(text).into_owned());
    }
    let length = u16_at(row, at + 1)? as usize;
    let text = row.get(at + 4..at + length).ok_or_else(cut)?;
    match flag {
        0x40 => Ok(String::from_utf8_lossy(text).into_owned()),
        0x90 => {
            let units = text
                .chunks_exact(2)
                .map(|b| u16::from_le_bytes([b[0], b[1]]));
            Ok(char::decode_utf16(units)
                .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
                .collect())
        }
        _ => Err(damaged("a text has an unknown encoding")),
    }
}

fn u16_at(bytes: &[u8], at: usize) -> Result<u16> {
    match bytes.get(at..at + 2) {
        Some(b) => Ok(u16::from_le_bytes([b[0], b[1]])),
        None => Err(damaged("a row is cut short")),
    }
}

fn u32_at(bytes: &[u8], at: usize) -> Result<u32> {
    match bytes.get(at..at + 4) {
        Some(b) => Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]])),
        None => Err(damaged("a row is cut short")),
    }
}

fn damaged(what: &str) -> Error {
    Error::Validation(format!("unreadable export.pdb: {what}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pdb::PdbBuilder;
    use crate::track::{BeatGrid, FileType, TrackAnalysis, Waveform};

    fn track(id: u32, title: &str) -> TrackAnalysis {
        TrackAnalysis {
            id,
            file_path: format!("/Contents/{id:016x}.mp3"),
            title: title.into(),
            artist: "Artist".into(),
            album: None,
            genre: None,
            label: None,
            duration_secs: 180.0,
            sample_rate: 44100,
            bit_depth: 16,
            bitrate: 320,
            bpm: 128.0,
            key: None,
            beat_grid: BeatGrid::default(),
            waveform: Waveform::default(),
            cue_points: Vec::new(),
            file_size: 1,
            file_hash: 1,
            year: None,
            comment: None,
            track_number: None,
            file_type: FileType::Mp3,
            quality: None,
        }
    }

    fn build(tracks: &[(u32, &str)], playlists: &[(&str, Vec<u32>)]) -> Vec<u8> {
        let mut pdb = PdbBuilder::new();
        for (id, title) in tracks {
            pdb.add_track(&track(*id, title), "PIONEER/USBANLZ/x/ANLZ0000.DAT");
        }
        for (i, (name, ids)) in playlists.iter().enumerate() {
            pdb.add_playlist(i as u32 + 1, 0, name, ids.clone());
        }
        pdb.build().unwrap()
    }

    #[test]
    fn reads_back_what_the_builder_wrote() {
        let long = "A title so long that it needs the long form ".repeat(4);
        let data = build(
            &[(3, "Short"), (7, "Canción ñ 日本"), (900, &long)],
            &[("Warm up", vec![900, 3]), ("Vacía", vec![])],
        );
        let content = read_pdb(&data).unwrap();

        let tracks: Vec<_> = content.tracks.iter().map(|t| (t.id, &*t.title)).collect();
        assert_eq!(tracks, [(3, "Short"), (7, "Canción ñ 日本"), (900, &*long)]);
        assert_eq!(content.tracks[1].path, "/Contents/0000000000000007.mp3");
        assert_eq!(content.playlists[0].name, "Warm up");
        assert_eq!(content.playlists[0].track_ids, [900, 3]);
        assert_eq!(content.playlists[1].name, "Vacía");
        assert!(content.playlists[1].track_ids.is_empty());
    }

    #[test]
    fn follows_tables_across_many_pages() {
        let tracks: Vec<_> = (1..=700).map(|id| (id, "Track")).collect();
        let ids: Vec<u32> = (1..=700).rev().collect();
        let content = read_pdb(&build(&tracks, &[("All", ids.clone())])).unwrap();
        assert_eq!(content.tracks.len(), 700);
        assert_eq!(content.playlists[0].track_ids, ids);
    }

    #[test]
    fn skips_rows_deleted_by_rekordbox() {
        let mut data = build(&[(1, "Kept"), (2, "Deleted")], &[]);
        let (index, last) = table_pages(&data, PageType::Tracks).unwrap().unwrap();
        assert_ne!(index, last);
        // Deleting only clears the row's presence bit.
        let mask = (last as usize + 1) * PAGE_SIZE - 4;
        assert_eq!(data[mask], 0b11);
        data[mask] = 0b01;
        let content = read_pdb(&data).unwrap();
        assert_eq!(content.tracks.len(), 1);
        assert_eq!(content.tracks[0].title, "Kept");
    }

    /// A stick another program wrote, made here with every kind of link.
    fn foreign_stick() -> Vec<u8> {
        let mut pdb = PdbBuilder::new();
        for (id, title) in [(5, "Uno"), (9, "Dos ñ")] {
            let mut t = track(id, title);
            t.file_path = format!("/Contents/Someone/Album/{title}.mp3");
            t.album = Some("Album".into());
            t.genre = Some("Techno".into());
            t.label = Some("Label".into());
            t.key = Some(crate::track::Key::from_rekordbox_id(3));
            t.bpm = 131.5;
            pdb.add_track_with_artwork(
                &t,
                &format!("PIONEER/USBANLZ/P040/0001C81{id}/ANLZ0000.DAT"),
                Some("/PIONEER/Artwork/00001/a1.jpg"),
            );
        }
        pdb.add_playlist(1, 0, "Rekordbox", vec![9, 5]);
        pdb.build().unwrap()
    }

    #[test]
    fn kept_tracks_come_back_as_they_were() {
        let stick = foreign_stick();
        let kept = read_kept(&stick).unwrap();
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[1].id, 9);
        assert_eq!(kept[1].title, "Dos ñ");
        assert_eq!(
            kept[1].analyze_path,
            "/PIONEER/USBANLZ/P040/0001C819/ANLZ0000.DAT"
        );
        let links = &kept[1].links;
        assert_eq!(
            (&*links.artist, &*links.genre, &*links.label),
            ("Artist", "Techno", "Label")
        );
        assert_eq!(
            links.album,
            Some(("Album".to_string(), "Artist".to_string()))
        );
        assert_eq!(links.artwork, "/PIONEER/Artwork/00001/a1.jpg");
        assert_eq!(links.key, crate::track::Key::from_rekordbox_id(3).name());
        assert_eq!(kept[1].analysis().bpm, 131.5);

        // Written again beside a track of ours, which takes the first ids of
        // every table: the kept ones' links move, and still say the same.
        let mut pdb = PdbBuilder::new();
        let mut ours = track(10, "Nuestra");
        ours.artist = "Otro".into();
        ours.genre = Some("House".into());
        ours.key = Some(crate::track::Key::from_rekordbox_id(7));
        pdb.add_track(&ours, "PIONEER/USBANLZ/P000/0000000A/ANLZ0000.DAT");
        for k in &kept {
            pdb.add_kept_track(k);
        }
        pdb.add_playlist(1, 0, "Rekordbox", vec![9, 10, 5]);
        let rebuilt = pdb.build().unwrap();

        let again = read_kept(&rebuilt).unwrap();
        assert_eq!(again.len(), 3);
        for (before, after) in kept.iter().zip(again.iter().filter(|k| k.id != 10)) {
            assert_eq!(
                (before.id, &before.title, &before.path),
                (after.id, &after.title, &after.path)
            );
            assert_eq!(before.analyze_path, after.analyze_path);
            assert_eq!(before.links, after.links);
            assert_eq!(before.strings, after.strings);
            let unlinked = |k: &KeptTrack| {
                let mut f = k.fixed.clone();
                for at in [0x0C, 0x1C, 0x20, 0x24, 0x28, 0x2C, 0x3C, 0x40, 0x44] {
                    f[at..at + 4].fill(0);
                }
                f
            };
            assert_eq!(unlinked(before), unlinked(after));
        }
        assert_ne!(
            kept[0].fixed[0x44..0x48],
            again[0].fixed[0x44..0x48],
            "the artist id moved"
        );
        assert_eq!(
            read_pdb(&rebuilt).unwrap().playlists[0].track_ids,
            [9, 10, 5]
        );
    }

    #[test]
    fn an_empty_database_is_not_an_error() {
        assert_eq!(read_pdb(&build(&[], &[])).unwrap(), PdbContent::default());
    }

    #[test]
    fn rejects_what_is_not_a_database() {
        assert!(read_pdb(b"").is_err());
        assert!(read_pdb(&[0; PAGE_SIZE]).is_err());
        assert!(read_pdb(&vec![b'x'; PAGE_SIZE * 3]).is_err());
    }

    /// A stick pulled out mid-write, or worse. Any answer will do but a panic
    /// or an endless loop.
    #[test]
    fn survives_damage() {
        let data = build(&[(1, "One"), (2, "Dos ñ")], &[("List", vec![1, 2])]);
        for pages in 0..data.len() / PAGE_SIZE {
            let _ = read_pdb(&data[..pages * PAGE_SIZE + 100]);
        }
        for at in (0..data.len()).filter(|at| data[*at] != 0) {
            for value in [0x00, 0x7F, 0xFF] {
                let mut broken = data.clone();
                broken[at] = value;
                let _ = read_pdb(&broken);
            }
        }
    }
}
