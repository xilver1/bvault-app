"""python -m unittest test_spotify (needs numpy; no network, no ffmpeg)."""
import json
import unittest

import numpy as np

import spotify


def page(tracks, title="Lista"):
    data = {"props": {"pageProps": {"state": {"data": {"entity": {"title": title, "trackList": tracks}}}}}}
    return f'<html><script id="__NEXT_DATA__" type="application/json">{json.dumps(data)}</script></html>'


def song(seed, seconds=60):
    """Something with the changing spectrum of music: a different tone sequence for each seed."""
    rng = np.random.default_rng(seed)
    notes = rng.uniform(80, 3000, size=seconds * 4)
    t = np.arange(spotify.RATE // 4) / spotify.RATE
    return np.concatenate([np.sin(2 * np.pi * f * t) + 0.3 * np.sin(4 * np.pi * f * t) for f in notes]).astype(np.float32)


class Playlist(unittest.TestCase):
    def test_links_of_every_kind_name_the_playlist(self):
        pid = "37i9dQZF1DX6J5NfMJS675"
        for url in (f"https://open.spotify.com/playlist/{pid}?si=abc", f"https://open.spotify.com/intl-es/playlist/{pid}",
                    f"Mira esto https://open.spotify.com/embed/playlist/{pid}", f"spotify:playlist:{pid}"):
            self.assertEqual(spotify.playlist_id(url), pid, url)
        self.assertIsNone(spotify.playlist_id("https://open.spotify.com/album/37i9dQZF1DX6J5NfMJS675"))

    def test_the_tracks_come_in_order_with_their_artists(self):
        html = page([
            {"uri": "spotify:track:" + "a" * 22, "title": "Uno", "subtitle": "Ana, Bea", "duration": 200500,
             "audioPreview": {"url": "https://p.scdn.co/mp3-preview/x"}},
            {"uri": "spotify:local:::x:1", "title": "Local", "subtitle": "Yo", "duration": 1000},
            {"uri": "spotify:track:" + "b" * 22, "title": "Dos", "subtitle": "Carla", "duration": 180000},
        ])
        got = spotify.parse_embed(html)
        self.assertEqual(got["title"], "Lista")
        self.assertEqual([t["title"] for t in got["tracks"]], ["Uno", "Dos"])
        self.assertEqual(got["tracks"][0]["artists"], ["Ana", "Bea"])
        self.assertEqual(got["tracks"][0]["duration_ms"], 200500)
        self.assertIsNone(got["tracks"][1]["preview_url"])

    def test_a_page_without_data_is_not_a_playlist(self):
        with self.assertRaises(ValueError):
            spotify.parse_embed("<html></html>")

    def test_only_spotifys_previews_are_fetched(self):
        wanted = spotify.Wanted.of({"title": "x", "artists": ["y"], "duration_ms": 1, "preview_url": "http://10.0.0.1/admin"})
        self.assertIsNone(wanted.preview_url)


class Listening(unittest.TestCase):
    def test_the_preview_is_found_in_its_recording_and_not_in_another(self):
        full = song(1)
        preview = spotify.bands(full[spotify.RATE * 20: spotify.RATE * 50])
        self.assertGreater(spotify.found_in(preview, spotify.bands(full)), spotify.SAME)
        self.assertLess(spotify.found_in(preview, spotify.bands(song(2))), spotify.SAME)

    def test_a_track_shorter_than_the_preview_is_not_it(self):
        self.assertEqual(spotify.found_in(spotify.bands(song(1)), spotify.bands(song(1, 10))), 0.0)


class Finding(unittest.TestCase):
    wanted = spotify.Wanted("Besos", ["Dúo"], 200_000, None)

    def run_find(self, music, video, sounds, preview=True, broken=(), heard=None):
        fetched = []

        def fetch(vid):
            if vid in broken:
                raise RuntimeError("HTTP Error 403")
            fetched.append(vid)
            return vid

        original = spotify.features
        spotify.features = lambda path: spotify.bands(sounds[path])
        try:
            p = spotify.bands(song(7)[: spotify.RATE * 30]) if preview else None
            removed = []
            real_remove = spotify.os.remove
            spotify.os.remove = removed.append
            try:
                return spotify.find(self.wanted, lambda where: {"music": music, "video": video}[where], fetch, p, heard), fetched
            finally:
                spotify.os.remove = real_remove
        finally:
            spotify.features = original

    def cand(self, vid, title="Besos", secs=200, channel="Dúo - Topic"):
        return {"id": vid, "title": title, "artists": [], "channel": channel, "secs": secs}

    def test_the_first_music_candidate_that_sounds_the_same_is_taken(self):
        music = [self.cand("remix", "Besos (Remix)", 260), self.cand("right")]
        (found, path), fetched = self.run_find(music, [], {"right": song(7), "remix": song(8)})
        self.assertEqual(found["id"], "right")
        self.assertEqual(fetched, ["right"])

    def test_a_video_is_heard_when_no_song_is_the_recording(self):
        music = [self.cand("cover")]
        video = [self.cand("cover"), self.cand("clip", "Besos (Video Oficial)", 215, "DuoVEVO")]
        (found, _), fetched = self.run_find(music, video, {"cover": song(8), "clip": song(7)})
        self.assertEqual(found["id"], "clip")
        self.assertEqual(fetched, ["cover", "clip"])

    def test_what_was_heard_is_told(self):
        heard = []
        music = [self.cand("cover"), self.cand("broken")]
        video = [self.cand("clip", "Besos (Video Oficial)", 215, "DuoVEVO")]
        self.run_find(music, video, {"cover": song(8), "clip": song(7)}, broken={"broken"}, heard=heard)
        self.assertEqual([(h["id"], h["where"]) for h in heard], [("cover", "music"), ("broken", "music"), ("clip", "video")])
        self.assertLess(heard[0]["similarity"], spotify.SAME)
        self.assertIn("403", heard[1]["error"])
        self.assertGreater(heard[2]["similarity"], spotify.SAME)

    def test_a_chosen_video_is_named_and_kept_only_if_it_is_a_video_id(self):
        base = {"title": "x", "artists": ["y"], "duration_ms": 1}
        self.assertEqual(spotify.Wanted.of({**base, "video_id": "dQw4w9WgXcQ"}).video_id, "dQw4w9WgXcQ")
        self.assertIsNone(spotify.Wanted.of({**base, "video_id": "../../etc"}).video_id)

    def test_nothing_sounding_the_same_means_it_is_not_there(self):
        with self.assertRaises(spotify.NotOnYouTube):
            self.run_find([self.cand("a")], [self.cand("b")], {"a": song(8), "b": song(9)})

    def test_a_download_that_failed_leaves_the_question_open(self):
        with self.assertRaisesRegex(RuntimeError, "403"):
            self.run_find([self.cand("a")], [self.cand("b")], {"b": song(9)}, broken={"a"})

    def test_without_a_preview_only_the_same_title_and_length_is_taken(self):
        music = [self.cand("long", secs=320), self.cand("other", "Otra", 200)]
        with self.assertRaises(spotify.NotOnYouTube):
            self.run_find(music, [], {}, preview=False)
        (found, _), _ = self.run_find(music + [self.cand("right", secs=201)], [], {}, preview=False)
        self.assertEqual(found["id"], "right")


if __name__ == "__main__":
    unittest.main()
