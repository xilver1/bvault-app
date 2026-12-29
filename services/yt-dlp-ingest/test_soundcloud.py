"""python -m unittest test_soundcloud (no network)."""
import unittest
from unittest import mock

import yt_dlp
from yt_dlp.extractor.soundcloud import SoundcloudBaseIE

import soundcloud


def stream(preset, protocol="hls", **more):
    return {"preset": preset, "url": "https://x", "format": {"protocol": protocol}, **more}


def track(n=1, **more):
    return {"kind": "track", "id": n, "permalink_url": f"https://soundcloud.com/a/t{n}", "title": f"T{n}",
            "user": {"username": "Uploader"}, "duration": 200_000, "policy": "ALLOW",
            "media": {"transcodings": [stream("aac_160k"), stream("abr_sq")]}, **more}


class WhatATrackGives(unittest.TestCase):
    def test_each_kind_of_track(self):
        self.assertEqual(soundcloud.quality(track()), "aac_160")
        self.assertEqual(soundcloud.quality(track(downloadable=True, has_downloads_left=True)), "original")
        # Its author's downloads ran out.
        self.assertEqual(soundcloud.quality(track(downloadable=True, has_downloads_left=False)), "aac_160")
        self.assertEqual(soundcloud.quality(track(media={"transcodings": [stream("aac_96k")]})), "low")
        self.assertEqual(soundcloud.quality(track(media={"transcodings": [stream("mp3_1_0", "progressive")]})), "low")
        self.assertEqual(soundcloud.quality(track(media={"transcodings": [stream("aac_256k", quality="hq")]})), "aac_160")
        self.assertEqual(soundcloud.quality(track(policy="SNIP")), "preview")
        self.assertEqual(soundcloud.quality(track(policy="BLOCK")), "blocked")
        drm = {"transcodings": [stream("aac_160k", "ctr-encrypted-hls"), stream("aac_160k", "cbc-encrypted-hls")]}
        self.assertEqual(soundcloud.quality(track(media=drm)), "drm")
        self.assertEqual(soundcloud.quality(track(media={"transcodings": []})), "blocked")
        # The author's own file is there even when the streams are encrypted.
        self.assertEqual(soundcloud.quality(track(media=drm, downloadable=True, has_downloads_left=True)), "original")

    def test_a_track_as_the_app_sees_it(self):
        view = soundcloud.track_view(track(publisher_metadata={"artist": "Label Artist"},
                                           artwork_url="https://i1.sndcdn.com/artworks-x-large.jpg",
                                           purchase_url="https://hypeddit.com/x"))
        self.assertEqual(view["artist"], "Label Artist")
        self.assertEqual(view["duration_seconds"], 200)
        self.assertEqual(view["artwork_url"], "https://i1.sndcdn.com/artworks-x-t300x300.jpg")
        self.assertEqual(view["external_download"], "https://hypeddit.com/x")
        plain = soundcloud.track_view(track(purchase_url="javascript:alert(1)"))
        self.assertEqual(plain["artist"], "Uploader")
        self.assertIsNone(plain["external_download"])

    def test_pages_hold_tracks_bare_or_inside_a_like(self):
        likes = [{"track": track(1)}, {"track": track(2)}, {"playlist": {"kind": "playlist"}}]
        self.assertEqual([t["title"] for t in soundcloud._tracks(likes)], ["T1", "T2"])
        self.assertEqual([t["title"] for t in soundcloud._tracks([track(3), {"kind": "user"}])], ["T3"])

    def test_only_a_track_page_is_downloaded_as_soundcloud(self):
        self.assertTrue(soundcloud.is_track("https://soundcloud.com/some-artist/a-track"))
        self.assertTrue(soundcloud.is_track("https://m.soundcloud.com/some_artist/a-track/s-AbC123"))
        self.assertTrue(soundcloud.is_track("https://soundcloud.com/some-artist/a-track?in=x/sets/y"))
        for url in ["https://soundcloud.com/some-artist", "https://soundcloud.com/some-artist/sets/a-set",
                    "https://soundcloud.com/some-artist/likes", "https://www.youtube.com/watch?v=x",
                    "https://soundcloud.com.evil.example/a/b", "http://soundcloud.com/a/b"]:
            self.assertFalse(soundcloud.is_track(url), url)


class FormatChoice(unittest.TestCase):
    """The format string, through yt-dlp's own selector."""

    def choose(self, *formats):
        ydl = yt_dlp.YoutubeDL({"quiet": True})
        chosen = list(ydl.build_format_selector(soundcloud.FORMAT)({
            "formats": [{"format_id": f, "ext": e, "url": "https://x", "vcodec": "none", "acodec": "x",
                         "quality": q} for f, e, q in formats],
            "has_merged_format": False, "incomplete_formats": False}))
        return [c["format_id"] for c in chosen]

    def test_the_original_first_then_the_best_stream_never_a_preview(self):
        self.assertEqual(self.choose(("hls_aac_160k", "m4a", 0), ("download", "wav", 10)), ["download"])
        self.assertEqual(self.choose(("hls_aac_160k", "m4a", 0), ("download", "aif", 10)), ["download"])
        # An original nothing here can read is left for the stream.
        self.assertEqual(self.choose(("hls_aac_160k", "m4a", 0), ("download", "ogg", 10)), ["hls_aac_160k"])
        self.assertEqual(self.choose(("hls_aac_96k", "m4a", -1), ("hls_aac_160k", "m4a", 0)), ["hls_aac_160k"])
        self.assertEqual(self.choose(("http_mp3_1_0_preview", "mp3", -1)), [])


def fake_sign_in(self, token):
    if token.startswith("good"):
        self._HEADERS["Authorization"] = f"OAuth {token}"


@mock.patch.object(SoundcloudBaseIE, "_initialize_pre_login", lambda self: setattr(self, "_CLIENT_ID", "id"))
@mock.patch.object(SoundcloudBaseIE, "_verify_oauth_token", fake_sign_in)
class Sessions(unittest.TestCase):
    def test_each_user_signs_in_alone(self):
        first = soundcloud.Session("good-first")
        second = soundcloud.Session("good-second")
        self.assertEqual(first.ie._HEADERS["Authorization"], "OAuth good-first")
        self.assertEqual(second.ie._HEADERS["Authorization"], "OAuth good-second")
        # Every extractor of a session goes out as its user.
        playlist = second.ydl.get_info_extractor("SoundcloudSet")
        self.assertEqual(playlist._HEADERS["Authorization"], "OAuth good-second")
        self.assertEqual(SoundcloudBaseIE._HEADERS, {})

    def test_a_refused_session_is_not_a_guest(self):
        soundcloud.Session("good-first")
        with self.assertRaises(soundcloud.SignIn):
            soundcloud.Session("expired")
        with self.assertRaises(soundcloud.SignIn):
            soundcloud.Session(None)

    def test_pages_are_only_soundcloud_s(self):
        session = soundcloud.Session("good")
        with self.assertRaises(ValueError):
            session.likes("http://10.0.0.1/admin")


@mock.patch.object(SoundcloudBaseIE, "_initialize_pre_login", lambda self: setattr(self, "_CLIENT_ID", "id"))
@mock.patch.object(SoundcloudBaseIE, "_verify_oauth_token", fake_sign_in)
class Links(unittest.TestCase):
    def test_a_track_link_opens_as_a_list_of_one(self):
        session = soundcloud.Session("good")
        with mock.patch.object(session, "resolve", return_value=track()):
            opened = session.playlist("https://soundcloud.com/a/t1")
        self.assertEqual([t["url"] for t in opened["tracks"]], ["https://soundcloud.com/a/t1"])

    def test_only_soundcloud_links_are_followed(self):
        for url in ["https://soundcloud.com/a/sets/b", "https://m.soundcloud.com/a/t1",
                    "https://soundcloud.com/discover/sets/personalized-tracks::u:1"]:
            self.assertTrue(soundcloud.LINK.fullmatch(url), url)
        self.assertTrue(soundcloud.SHORT_LINK.fullmatch("https://on.soundcloud.com/AbC12"))
        for url in ["https://soundcloud.com.evil.example/a", "http://soundcloud.com/a", "https://on.soundcloud.com/a/b"]:
            self.assertFalse(soundcloud.LINK.fullmatch(url) or soundcloud.SHORT_LINK.fullmatch(url), url)


class Downloads(unittest.TestCase):
    def download(self, found):
        turns = []
        session = mock.Mock()
        session.resolve.return_value = found
        session.ydl.extract_info.return_value = {"requested_downloads": [{"filepath": "/tmp/1.wav"}], "title": "x"}
        result = soundcloud.download(lambda options: session, found.get("permalink_url"), "/tmp",
                                     lambda: turns.append(1))
        return result, turns, session

    def test_only_an_original_waits_for_its_turn(self):
        (path, title, artist), turns, _ = self.download(track(downloadable=True, has_downloads_left=True))
        self.assertEqual((path, title, artist, turns), ("/tmp/1.wav", "T1", "Uploader", [1]))
        _, turns, _ = self.download(track())
        self.assertEqual(turns, [])

    def test_what_cant_be_had_is_not_even_tried(self):
        for found, why in [(track(policy="SNIP"), "30-second"), (track(policy="BLOCK"), "not available"),
                           (track(media={"transcodings": [stream("aac_160k", "ctr-encrypted-hls")]}), "DRM")]:
            session = mock.Mock()
            session.resolve.return_value = found
            with self.assertRaisesRegex(soundcloud.NotDownloadable, why):
                soundcloud.download(lambda options: session, "https://soundcloud.com/a/t1", "/tmp", lambda: None)
            session.ydl.extract_info.assert_not_called()


if __name__ == "__main__":
    unittest.main()
