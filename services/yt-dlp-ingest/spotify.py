"""Spotify playlists, downloaded from YouTube.

Spotify only says which recordings, and in what order; the audio comes from YouTube.
Each track is looked for with yt-dlp, first among YouTube Music's songs (the labels'
own uploads), then among all videos, and a candidate is kept only if Spotify's
30-second preview is found inside its audio: the same title can be a remix, a live
take or a cover, and only listening tells them apart. Measured on two playlists
(docs/android/milestones.md, M17): the same recording scores 0.98-0.997, another
song at most 0.86.
"""
import json
import os
import re
import subprocess
import unicodedata
import urllib.parse
import urllib.request
from dataclasses import dataclass
from typing import Callable, Optional

import numpy as np

# The page Spotify shows inside other sites: public, no account, and the order,
# length and preview of up to 100 tracks.
EMBED = "https://open.spotify.com/embed/playlist/{}"
PLAYLIST_ID = re.compile(r"(?:open\.spotify\.com/(?:intl-[a-z]{2}/)?(?:embed/)?playlist/|spotify:playlist:)([A-Za-z0-9]{22})")
TRACK_ID = re.compile(r"^[A-Za-z0-9]{22}$")
PREVIEW_HOST = "p.scdn.co"
BROWSER = {"User-Agent": "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0 Safari/537.36"}

RATE, HOP, NFFT, BANDS = 11025, 256, 1024, 24
# The same recording scored 0.98-0.997 in the measurement; another song, at most 0.86.
SAME = 0.95
CANDIDATES = 3


# Clients recognise the failure by this text.
NOT_ON_YOUTUBE = "Not on YouTube: no candidate is the recording Spotify has"


class NotOnYouTube(Exception):
    """Every candidate was heard, and none is the recording Spotify has."""


@dataclass
class Wanted:
    title: str
    artists: list
    duration_ms: int
    preview_url: Optional[str]
    # The video already found to be it, when the user chose it.
    video_id: Optional[str] = None

    @staticmethod
    def of(payload: dict) -> "Wanted":
        preview = payload.get("preview_url")
        # Only Spotify's own previews: this service can reach the inside of the cluster.
        if preview and urllib.parse.urlparse(preview).hostname != PREVIEW_HOST:
            preview = None
        video = payload.get("video_id")
        if video and not re.fullmatch(r"[A-Za-z0-9_-]{11}", video):
            video = None
        return Wanted(payload["title"], list(payload.get("artists") or []), int(payload["duration_ms"]), preview, video)

    @property
    def query(self) -> str:
        return f"{self.artists[0]} {self.title}" if self.artists else self.title


# ---- the playlist ---------------------------------------------------------------

def playlist_id(url: str) -> Optional[str]:
    found = PLAYLIST_ID.search(url)
    return found[1] if found else None


def read_playlist(list_id: str) -> dict:
    """Title and tracks of a public playlist, in its order. Up to 100 tracks."""
    html = urllib.request.urlopen(urllib.request.Request(EMBED.format(list_id), headers=BROWSER), timeout=20).read().decode()
    return parse_embed(html)


def parse_embed(html: str) -> dict:
    found = re.search(r'<script id="__NEXT_DATA__"[^>]*>(.*?)</script>', html, re.S)
    if not found:
        raise ValueError("no playlist data on the page")
    entity = json.loads(found[1])["props"]["pageProps"]["state"]["data"]["entity"]
    tracks = []
    for t in entity.get("trackList") or []:
        uri = t.get("uri") or ""
        track_id = uri.rsplit(":", 1)[-1]
        if not uri.startswith("spotify:track:") or not TRACK_ID.match(track_id):
            continue  # local files and podcast episodes
        tracks.append({
            "id": track_id,
            "title": t.get("title") or "",
            # "A, B": the separator is a comma and a no-break space.
            "artists": [a.strip() for a in (t.get("subtitle") or "").replace(" ", " ").split(",") if a.strip()],
            "duration_ms": int(t.get("duration") or 0),
            "preview_url": (t.get("audioPreview") or {}).get("url"),
        })
    return {"title": entity.get("title") or entity.get("name") or "Spotify", "tracks": tracks}


# ---- which candidate --------------------------------------------------------------

def norm(s: str) -> str:
    s = unicodedata.normalize("NFKD", (s or "").lower())
    s = "".join(c for c in s if not unicodedata.combining(c))
    return re.sub(r"[^a-z0-9]+", " ", s).strip()


def words(s: str) -> set:
    return set(norm(s).split()) - {"feat", "ft", "the", "a", "original", "mix"}


def rank(wanted: Wanted, candidates: list) -> list:
    """The candidates most likely to be the recording first: same length, title, artist, a label's upload."""
    want = words(wanted.title)
    names = {norm(a) for a in wanted.artists if norm(a)}
    secs = wanted.duration_ms / 1000

    def score(c):
        diff = abs((c.get("secs") or 0) - secs)
        title = len(want & words(c.get("title"))) / max(1, len(want))
        artist = any(norm(a) in names or any(n in norm(a) for n in names) for a in c.get("artists") or []) or any(
            n in norm(c.get("channel")) for n in names)
        topic = (c.get("channel") or "").endswith(" - Topic")
        return (diff <= 3) * 4 + title * 2 + artist * 2 + topic - min(diff, 60) / 60

    return sorted(candidates, key=score, reverse=True)


def plausible(wanted: Wanted, candidate: dict) -> bool:
    """Without a preview to listen to, only a candidate that agrees on everything else is taken."""
    want = words(wanted.title)
    same_length = abs((candidate.get("secs") or 0) - wanted.duration_ms / 1000) <= 3
    return same_length and len(want & words(candidate.get("title"))) >= max(1, len(want) // 2)


# ---- listening --------------------------------------------------------------------

def features(path: str) -> np.ndarray:
    """Per-frame energy in 24 bands, each frame scaled to unit length: what a recording sounds like over time."""
    pcm = subprocess.run(
        ["ffmpeg", "-v", "quiet", "-i", path, "-ac", "1", "-ar", str(RATE), "-f", "f32le", "-"],
        capture_output=True, check=True,
    ).stdout
    return bands(np.frombuffer(pcm, np.float32))


def bands(x: np.ndarray) -> np.ndarray:
    if len(x) < NFFT:
        return np.zeros((0, BANDS))
    frames = np.lib.stride_tricks.sliding_window_view(x, NFFT)[::HOP] * np.hanning(NFFT)
    spec = np.abs(np.fft.rfft(frames, axis=1)) ** 2
    edges = np.geomspace(4, spec.shape[1] - 1, BANDS + 1).astype(int)
    out = np.log1p(np.stack([spec[:, a:b].sum(1) for a, b in zip(edges[:-1], edges[1:])], 1) * 1e3)
    out -= out.mean(1, keepdims=True)
    return out / (np.linalg.norm(out, axis=1, keepdims=True) + 1e-9)


def found_in(preview: np.ndarray, full: np.ndarray) -> float:
    """How alike the preview is to the part of the full track that resembles it most, from 0 to 1."""
    if len(preview) == 0 or len(full) < len(preview):
        return 0.0
    n = len(full) + len(preview)
    size = 1 << (n - 1).bit_length()
    total = np.zeros(size)
    for b in range(BANDS):
        total += np.fft.irfft(np.fft.rfft(full[:, b], size) * np.conj(np.fft.rfft(preview[:, b], size)), size)
    return float(total[: len(full) - len(preview) + 1].max() / len(preview))


# ---- finding it -------------------------------------------------------------------

def find(wanted: Wanted, search: Callable[[str], list], fetch: Callable[[str], str], preview: Optional[np.ndarray],
         heard: Optional[list] = None):
    """The candidate that is the recording, and the file `fetch` left it in.

    `search(where)` gives candidates (dicts with id, title, artists, channel, secs)
    from "music" or "video"; `fetch(id)` downloads one and returns its path. Raises
    NotOnYouTube when every candidate was heard and none is it; a candidate that
    could not be downloaded leaves the question open, so its error is raised instead.
    Each candidate tried goes into `heard`, with where it was found and how alike it
    sounded (`similarity`, null without a preview) or why it couldn't be heard.
    """
    heard = [] if heard is None else heard
    failure = None
    seen = set()
    for where in ("music", "video"):
        candidates = rank(wanted, [c for c in search(where) if c["id"] not in seen])[:CANDIDATES]
        seen.update(c["id"] for c in candidates)
        for candidate in candidates:
            if preview is None and not plausible(wanted, candidate):
                continue
            try:
                path = fetch(candidate["id"])
            except Exception as e:  # noqa: BLE001 - the next one may download
                failure = e
                heard.append({**candidate, "where": where, "similarity": None, "error": str(e)[:200]})
                continue
            similarity = None if preview is None else round(found_in(preview, features(path)), 3)
            heard.append({**candidate, "where": where, "similarity": similarity})
            if similarity is None or similarity >= SAME:
                return candidate, path
            os.remove(path)
    if failure is not None:
        raise failure
    raise NotOnYouTube(NOT_ON_YOUTUBE)
