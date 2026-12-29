"""SoundCloud with each user's own account (Android milestone M25).

yt-dlp does the hard parts: finding the web's client_id, checking the session,
passing as Chrome before DataDome, paging, picking the original file or the best
AAC, refusing previews and DRM, and fetching HLS. Its lists, though, carry no
more than a link and a title per track (yt-dlp issue 17120), so what downloading
each would give is read here from the JSON its own client fetches. Asking yt-dlp
for each track instead would request every original's link, and SoundCloud gives
an account about 10 a minute.

The session is the account's `oauth_token`, which the gateway stores encrypted.
"""
import re
from typing import Callable, Optional

import yt_dlp
from yt_dlp.networking.impersonate import ImpersonateTarget

API = "https://api-v2.soundcloud.com/"
PAGE = 200
# A search answers faster in pages of 50, as the web asks for them.
SEARCH_PAGE = 50
# yt-dlp asks for a playlist's missing tracks 50 at a time, as the web does.
IDS_AT_ONCE = 50
# A user's library, followed page by page, stops here.
MAX_PLAYLISTS = 500

# What the gateway accepts and the rest of BeatVault can read and export.
READABLE = "mp3|wav|aiff|aif|flac|m4a|aac"
# The file its author uploaded if allowed and readable; if not, the best stream that
# is not a 30-second preview. Never converted.
FORMAT = f"download[ext~='^({READABLE})$']/bestaudio[format_id!=download][format_id!*=preview]"


# Every yt-dlp extractor that may run for a SoundCloud link.
EXTRACTORS = (
    "Soundcloud", "SoundcloudEmbed", "SoundcloudSet", "SoundcloudPlaylist", "SoundcloudUser",
    "SoundcloudUserPermalink", "SoundcloudTrackStation", "SoundcloudRelated", "SoundcloudSearch",
)


# A link the app may open: any page of the site, or a short link from its app.
LINK = re.compile(r"https://(?:m\.|www\.)?soundcloud\.com/[\w-]+(?:/[\w:%.-]+)*/?")
SHORT_LINK = re.compile(r"https://on\.soundcloud\.com/\w+/?")


class SignIn(Exception):
    """No session, or SoundCloud no longer accepts it: the user has to sign in."""


class NotDownloadable(Exception):
    """The track can't be had, whatever is tried again."""


def is_track(url: str) -> bool:
    """A single track's page, as the gateway checks it."""
    m = re.fullmatch(r"https://(?:m\.)?soundcloud\.com/([\w-]+)/([\w-]+)(?:/(s-[\w-]+))?/?(?:[?#].*)?", url or "")
    return bool(m) and m.group(2) not in {
        "sets", "likes", "reposts", "tracks", "albums", "popular-tracks", "spotlight", "comments"}


# ---- what a track would give ---------------------------------------------------

def _encrypted(transcoding: dict) -> bool:
    return (transcoding.get("format") or {}).get("protocol", "").startswith(("ctr-", "cbc-"))


def quality(track: dict) -> str:
    """What downloading `track` would give, from SoundCloud's own description of it:

    original  the file its author uploaded (allowed, and downloads left)
    aac_160   the usual stream, AAC of 160 kbps or more
    low       AAC 96, MP3 128 or Opus: its author uploaded a poor file
    preview   Go+ only: 30 seconds for an account without it
    drm       encrypted
    blocked   not available here
    """
    if track.get("downloadable") and track.get("has_downloads_left"):
        return "original"
    if track.get("policy") == "BLOCK":
        return "blocked"
    if track.get("policy") == "SNIP":
        return "preview"
    transcodings = (track.get("media") or {}).get("transcodings") or []
    clear = [t for t in transcodings if not _encrypted(t) and not t.get("snipped")]
    if not clear:
        return "drm" if any(_encrypted(t) for t in transcodings) else "blocked"
    rates = [int(m.group(1)) for t in clear if (m := re.search(r"(\d+)k$", t.get("preset") or ""))]
    hq = any(t.get("quality") == "hq" for t in clear)
    return "aac_160" if hq or any(r >= 160 for r in rates) else "low"


def _artwork(item: dict) -> Optional[str]:
    url = item.get("artwork_url") or item.get("calculated_artwork_url") or (item.get("user") or {}).get("avatar_url")
    # "-large" is 100 px; the list shows them at about 56 dp.
    return url.replace("-large.", "-t300x300.") if url else None


def track_view(track: dict) -> dict:
    """A track as the gateway forwards it to the app."""
    duration = track.get("full_duration") or track.get("duration")
    external = track.get("purchase_url")
    return {
        "url": track.get("permalink_url"),
        "title": track.get("title") or "",
        "artist": (track.get("publisher_metadata") or {}).get("artist") or (track.get("user") or {}).get("username"),
        "duration_seconds": duration / 1000 if duration else None,
        "artwork_url": _artwork(track),
        "quality": quality(track),
        "external_download": external if external and external.startswith(("https://", "http://")) else None,
    }


def _tracks(collection: list) -> list:
    """The tracks of a page, which may hold them bare or inside a like."""
    found = []
    for item in collection or []:
        track = item.get("track") if isinstance(item.get("track"), dict) else item
        if track.get("kind") == "track" and track.get("permalink_url"):
            found.append(track_view(track))
    return found


# ---- a session -------------------------------------------------------------------

class Session:
    """yt-dlp signed in as one user. Use one per request: yt-dlp keeps SoundCloud's
    session header in a dictionary every extractor shares, so two users' requests
    in the same process would otherwise both go out as whoever signed in first."""

    def __init__(self, token: Optional[str], options: Optional[dict] = None):
        if not token:
            raise SignIn("no SoundCloud session")
        self.ydl = yt_dlp.YoutubeDL({
            "quiet": True,
            "no_warnings": True,
            "username": "oauth",
            "password": token,
            "impersonate": ImpersonateTarget.from_str("chrome"),
            **(options or {}),
        })
        self.ie = self.ydl.get_info_extractor("Soundcloud")
        # A dictionary of this session's own, shared by its SoundCloud extractors:
        # whichever signs in first fills it, and the rest find it filled.
        headers = {}
        for key in EXTRACTORS:
            self.ydl.get_info_extractor(key)._HEADERS = headers
        self.ie.initialize()
        if "Authorization" not in headers:
            # yt-dlp would carry on as a guest without a word (issue 17120).
            raise SignIn("SoundCloud does not accept the session")
        self._me = None

    def get(self, path_or_url: str, **query) -> dict:
        url = path_or_url if path_or_url.startswith(API) else API + path_or_url
        return self.ie._call_api(url, None, query=query, headers=self.ie._HEADERS)

    def me(self) -> dict:
        if self._me is None:
            self._me = self.get("me")
        return self._me

    def resolve(self, url: str) -> dict:
        return self.get(self.ie._resolv_url(url))

    # ---- lists ----

    def _page(self, path: str, next_url: Optional[str], **query) -> dict:
        if next_url:
            if not next_url.startswith(API):
                raise ValueError("not a SoundCloud page")
            page = self.get(next_url)
        else:
            page = self.get(path, **{"limit": PAGE, "linked_partitioning": 1, **query})
        return {"tracks": _tracks(page.get("collection")), "next": page.get("next_href")}

    def likes(self, next_url: Optional[str] = None) -> dict:
        if next_url:
            return self._page("", next_url)
        return self._page(f"users/{self.me()['id']}/track_likes", None)

    def search(self, q: str, next_url: Optional[str] = None) -> dict:
        return self._page("search/tracks", next_url, q=q, limit=SEARCH_PAGE)

    def playlists(self) -> list:
        """The user's own playlists, those they like, and those SoundCloud makes for them."""
        me = self.me()["id"]
        found, seen = [], set()

        def add(playlist: dict, kind: str):
            url = playlist.get("permalink_url")
            if not url or url in seen:
                return
            seen.add(url)
            if kind == "liked" and (playlist.get("user") or {}).get("id") == me:
                kind = "own"
            count = playlist.get("track_count")
            found.append({
                "title": playlist.get("title") or "",
                "url": url,
                "kind": kind,
                "track_count": count if count is not None else len(playlist.get("tracks") or []) or None,
                "artwork_url": _artwork(playlist),
            })

        page = self.get(f"users/{me}/playlists_without_albums", limit=PAGE, linked_partitioning=1)
        for playlist in page.get("collection") or []:
            add(playlist, "own")
        page = self.get("me/library/all", limit=PAGE, linked_partitioning=1)
        while True:
            for item in page.get("collection") or []:
                if item.get("system_playlist"):
                    add(item["system_playlist"], "for_you")
                elif item.get("playlist"):
                    add(item["playlist"], "liked")
            next_url = page.get("next_href")
            if not next_url or len(found) >= MAX_PLAYLISTS:
                break
            page = self.get(next_url)
        return found

    def playlist(self, url: str) -> dict:
        """What a link leads to: a set, an album or one SoundCloud made for the user,
        with every track; or a single track, as a list of one."""
        if SHORT_LINK.fullmatch(url):
            # What the SoundCloud app shares: a redirect to the real page.
            from yt_dlp.networking import HEADRequest
            url = self.ydl.urlopen(HEADRequest(url)).url.split("?")[0]
            if not LINK.fullmatch(url):
                raise ValueError("not a SoundCloud link")
        found = self.resolve(url)
        if found.get("kind") == "track":
            return {"title": found.get("title") or "", "url": found.get("permalink_url") or url,
                    "tracks": _tracks([found])}
        if found.get("kind") not in ("playlist", "system-playlist"):
            raise ValueError("not a playlist")
        stubs = found.get("tracks") or []
        full = {t["id"]: t for t in stubs if t.get("permalink_url")}
        missing = [str(t["id"]) for t in stubs if t.get("id") is not None and t["id"] not in full]
        for start in range(0, len(missing), IDS_AT_ONCE):
            ids = ",".join(missing[start:start + IDS_AT_ONCE])
            query = {"ids": ids}
            if found.get("kind") == "playlist":
                query["playlistId"] = found["id"]
                if found.get("secret_token"):
                    query["playlistSecretToken"] = found["secret_token"]
            for track in self.get("tracks", **query):
                full[track["id"]] = track
        ordered = [full[t["id"]] for t in stubs if t.get("id") in full]
        return {"title": found.get("title") or "", "url": found.get("permalink_url") or url, "tracks": _tracks(ordered)}


# ---- downloading -------------------------------------------------------------------

def download(session_for: Callable[[dict], Session], url: str, folder: str, wait_turn: Callable[[], None]) -> tuple:
    """Download the track at `url` into `folder` as its best file; (path, title, artist).

    `session_for(options)` signs in with the yt-dlp options given; `wait_turn` blocks
    until this account may ask SoundCloud for another original file.
    """
    session = session_for({
        "format": FORMAT,
        "outtmpl": "%(id)s.%(ext)s",
        "paths": {"home": folder, "temp": folder},
        # An original's link refused with a 429 is asked for again (yt-dlp 2026.06).
        "extractor_retries": 3,
        "retry_sleep_functions": {"extractor": lambda n: 20},
        "noprogress": True,
    })
    track = session.resolve(url)
    if track.get("kind") != "track":
        raise NotDownloadable("not a SoundCloud track")
    kind = quality(track)
    if kind == "drm":
        raise NotDownloadable("SoundCloud: this track is DRM protected")
    if kind == "preview":
        raise NotDownloadable("SoundCloud: only a 30-second preview, the track is for Go+")
    if kind == "blocked":
        raise NotDownloadable("SoundCloud: this track is not available here")
    if kind == "original":
        wait_turn()
    info = session.ydl.extract_info(url, download=True)
    path = info["requested_downloads"][0]["filepath"]
    view = track_view(track)
    return path, view["title"] or info.get("title") or "Unknown Title", view["artist"] or "Unknown Artist"
