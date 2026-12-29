import os
import logging
import re
import sys
import tempfile
import random
import asyncio
from typing import Optional
from fastapi import FastAPI, HTTPException, Header
import httpx
import shutil, uuid
import time
import mimetypes
from datetime import datetime, timezone
import urllib.error
import urllib.parse
import yt_dlp
from yt_dlp.networking.impersonate import ImpersonateTarget

import spotify
import soundcloud
from anyio import CapacityLimiter, to_thread

from opentelemetry import trace
from opentelemetry.exporter.otlp.proto.http.trace_exporter import OTLPSpanExporter
from opentelemetry.instrumentation.fastapi import FastAPIInstrumentor
from opentelemetry.instrumentation.httpx import HTTPXClientInstrumentor
from opentelemetry.sdk.resources import SERVICE_NAME, Resource
from opentelemetry.sdk.trace import TracerProvider
from opentelemetry.sdk.trace.export import BatchSpanProcessor
from opentelemetry.trace import SpanKind, Status, StatusCode
from opentelemetry.trace.propagation.tracecontext import TraceContextTextMapPropagator

# Logs go to stdout, where the Alloy DaemonSet tails the pod log and ships it to
# Loki. Two things are needed for that to be worth anything in a container:
#
#   * A real level on every line. Bare `print` carries none, so LogQL can't
#     filter this service by severity the way it can the Rust ones.
#   * Unbuffered output. Python block-buffers stdout when it isn't a TTY, so a
#     crash otherwise takes the last few KB of logs with it — precisely the
#     lines worth reading. `PYTHONUNBUFFERED=1` is set in the Dockerfile.
#
# uvicorn configures its own loggers and leaves the root logger alone, so this
# stands regardless of import order; its startup/access lines keep uvicorn's
# format and still reach Loki.
logging.basicConfig(
    level=os.getenv("LOG_LEVEL", "INFO").upper(),
    format="%(asctime)s %(levelname)-7s %(name)s: %(message)s",
    datefmt="%Y-%m-%dT%H:%M:%S%z",
    stream=sys.stdout,
)
log = logging.getLogger("yt-dlp-ingest")


class _DropHealthyProbes(logging.Filter):
    """Keep the kubelet readiness probe out of Loki.

    It hits /health every 10s — ~8.6k lines a day that say nothing. Only
    successful probes are dropped; a failing one is exactly what you'd want to
    see, so anything >=400 still gets through.
    """

    def filter(self, record: logging.LogRecord) -> bool:
        # uvicorn logs access lines as
        # ("%s - \"%s %s HTTP/%s\" %d", client, method, path, version, status)
        args = record.args
        if isinstance(args, tuple) and len(args) >= 5:
            path, status = args[2], args[4]
            return not (path == "/health" and isinstance(status, int) and status < 400)
        return True


logging.getLogger("uvicorn.access").addFilter(_DropHealthyProbes())


# yt-dlp writes to stdout itself unless handed a logger. Raw prints reach the
# pod log, so Alloy ships them either way — but they arrive as levelless text
# that can't be filtered or separated from the service's own lines. Routing
# them through `logging` puts a level on each one and files them under their
# own logger name, so LogQL can isolate extractor chatter from ingest events.
_ytdlp_log = log.getChild("yt-dlp")


class _YtDlpLogger:
    """Adapts yt-dlp's logger protocol onto the stdlib logger.

    For youtube-dl compatibility yt-dlp funnels *both* debug and info through
    `debug()`, distinguishing them only by a "[debug] " prefix. Splitting them
    back into real levels has to happen here — otherwise every extractor
    internal lands in Loki at INFO, which is the noise this replaced.
    """

    def debug(self, msg: str) -> None:
        if msg.startswith("[debug] "):
            _ytdlp_log.debug("%s", msg[len("[debug] "):])
        else:
            _ytdlp_log.info("%s", msg)

    def info(self, msg: str) -> None:
        _ytdlp_log.info("%s", msg)

    def warning(self, msg: str) -> None:
        _ytdlp_log.warning("%s", msg)

    def error(self, msg: str) -> None:
        _ytdlp_log.error("%s", msg)


_YTDLP_LOGGER = _YtDlpLogger()


def _init_tracing() -> bool:
    """Export spans to Tempo over OTLP/HTTP, or do nothing at all.

    Deliberately the same contract as the Rust services: with no
    OTEL_EXPORTER_OTLP_ENDPOINT in the environment no SDK is installed, so local
    runs behave exactly as before, and a collector that is misconfigured or down
    costs a warning rather than the ingestion pipeline.

    Endpoint, headers and resource attributes are read from the standard OTEL_*
    environment by the SDK itself, so the generic endpoint variable gets
    /v1/traces appended exactly as it does on the Rust side.
    """
    if os.getenv("OTEL_SDK_DISABLED", "false").lower() == "true":
        return False
    endpoint = os.getenv("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT") or os.getenv(
        "OTEL_EXPORTER_OTLP_ENDPOINT"
    )
    if not endpoint:
        return False
    # A bare host:port is accepted here but fails on every single export
    # ("No connection adapters were found"), so catch it once at startup
    # instead of once per batch, forever.
    if not endpoint.startswith(("http://", "https://")):
        log.error(
            "OTLP endpoint %r has no scheme (expected e.g. http://host:4318); "
            "continuing without traces",
            endpoint,
        )
        return False

    try:
        service = os.getenv("OTEL_SERVICE_NAME") or "bvault-yt-dlp-ingest"
        provider = TracerProvider(resource=Resource.create({SERVICE_NAME: service}))
        provider.add_span_processor(BatchSpanProcessor(OTLPSpanExporter()))
        trace.set_tracer_provider(provider)
        log.info("otlp trace export enabled (service=%s)", service)
        return True
    except Exception:
        log.exception("otlp trace export unavailable; continuing without traces")
        return False


TRACING_ENABLED = _init_tracing()
# Safe either way: with no provider installed this hands back a no-op tracer, so
# the instrumentation below and the job spans need no enabled/disabled branches.
tracer = trace.get_tracer("bvault-yt-dlp-ingest")

app = FastAPI(title="BeatVault yt-dlp Ingestion Service")

if TRACING_ENABLED:
    # Server spans. /health is excluded for the same reason it is filtered out
    # of the logs: the readiness probe every 10s is noise, not traffic.
    FastAPIInstrumentor.instrument_app(app, excluded_urls="health")
    # Client spans for every httpx call back to the gateway — claim, report,
    # cookie sync, upload. Each one pairs with the gateway's server span to draw
    # a yt-dlp-ingest → gateway edge in the service graph.
    HTTPXClientInstrumentor().instrument()

@app.on_event("startup")
async def startup_event():
    # Limit concurrent yt-dlp/ffmpeg jobs to 2 per pod to prevent CPU starvation and OOM kills.
    limiter = to_thread.current_default_thread_limiter()
    limiter.total_tokens = 2

    # Once before any thread does: yt-dlp registers its plugins on first use, and two
    # threads at once fail with "PoTokenProvider already registered".
    try:
        with yt_dlp.YoutubeDL({'quiet': True, 'no_warnings': True, 'logger': _YTDLP_LOGGER}):
            pass
    except Exception:
        log.exception("yt-dlp pre-init failed")

    # Start a single claim loop that manages concurrency internally
    asyncio.create_task(claim_worker_loop())
    asyncio.create_task(check_worker_loop())

GATEWAY_URL = os.getenv("GATEWAY_URL", "http://gateway.bvault-prod.svc.cluster.local:8080")
INTERNAL_API_KEY = os.getenv("INTERNAL_API_KEY", "")
POT_PROVIDER_URL = os.getenv("POT_PROVIDER_URL", "http://127.0.0.1:4416")
MAX_RETRIES = int(os.getenv("MAX_RETRIES", "10"))
# Attempts in total for a video YouTube says is unavailable. Each one tries another
# mix of player clients, so a few are worth it; the full MAX_RETRIES takes minutes.
UNAVAILABLE_ATTEMPTS = int(os.getenv("UNAVAILABLE_ATTEMPTS", "3"))
BASE_BACKOFF_SECONDS = float(os.getenv("BASE_BACKOFF_SECONDS", "10.0"))

async def claim_worker_loop():
    log.info("worker loop started")
    claim_url = f"{GATEWAY_URL.rstrip('/')}/internal/jobs/claim"
    headers = {}
    if INTERNAL_API_KEY:
        headers["X-Internal-Key"] = INTERNAL_API_KEY

    # Limit to 2 total active jobs running
    semaphore = asyncio.Semaphore(2)

    async def handle_job(job):
        url = job["payload"]["url"]
        user_id = job["payload"]["user_id"]
        # A Spotify track: which video it is has to be found first.
        match = job["payload"].get("match")
        job_id = job["id"]

        # Join the trace of whoever asked for this ingest. The gateway stored its
        # traceparent on the job row and hands it back on claim; adopting it as a
        # remote parent makes this span the *consumer* half of the queue's
        # service-graph edge, rather than a trace that appears from nowhere
        # minutes after the request that caused it returned.
        traceparent = job.get("traceparent")
        parent = (
            TraceContextTextMapPropagator().extract({"traceparent": traceparent})
            if traceparent
            else None
        )

        with tracer.start_as_current_span(
            "ytdlp-ingest-job",
            context=parent,
            # Must mirror the producer side in the gateway's Queue::enqueue, or
            # Tempo has nothing to pair this with.
            kind=SpanKind.CONSUMER,
            attributes={
                "messaging.system": "postgresql",
                "messaging.operation.name": "process",
                "messaging.destination.name": "yt_dlp_ingest",
                "job.id": job_id,
            },
        ) as span:
            try:
                unavailable = 0
                for attempt in range(MAX_RETRIES + 1):
                    span.set_attribute("job.attempt", attempt + 1)
                    # The thread limiter ensures only 2 of these actually run concurrently
                    success, permanent, err_str, track_hash = await to_thread.run_sync(process_yt_dlp_once, url, user_id, job_id, GATEWAY_URL, match)

                    if success:
                        _report_job(job_id, user_id, GATEWAY_URL, ok=True, track_hash=track_hash)
                        return

                    if "This video is unavailable" in err_str:
                        unavailable += 1
                        permanent = permanent or unavailable >= UNAVAILABLE_ATTEMPTS

                    if permanent:
                        log.error("job %s gave up on attempt %d: %s", job_id, attempt + 1, err_str)
                        span.set_status(Status(StatusCode.ERROR, err_str))
                        _report_job(job_id, user_id, GATEWAY_URL, ok=False, error=err_str)
                        return

                    if attempt < MAX_RETRIES:
                        sleep_time = random.uniform(0, min(120.0, BASE_BACKOFF_SECONDS * (2 ** attempt)))
                        log.warning(
                            "job %s failed on attempt %d/%d: %s — retrying in %.2fs",
                            job_id, attempt + 1, MAX_RETRIES + 1, err_str, sleep_time,
                        )
                        await asyncio.sleep(sleep_time)

                span.set_status(Status(StatusCode.ERROR, err_str))
                log.error(
                    "job %s permanently failed after %d attempts: %s",
                    job_id, MAX_RETRIES + 1, err_str,
                )
                _report_job(job_id, user_id, GATEWAY_URL, ok=False, error=err_str)
            finally:
                semaphore.release()

    async with httpx.AsyncClient(timeout=30.0) as client:
        while True:
            try:
                await semaphore.acquire()
                res = await client.post(claim_url, json={"kind": "yt_dlp_ingest", "lease_secs": 1800}, headers=headers)
                if res.status_code == 204:
                    semaphore.release()
                    await asyncio.sleep(5)
                    continue

                res.raise_for_status()
                job = res.json()
                
                # Spawn a background task for the job so the claim loop can immediately fetch the next one
                asyncio.create_task(handle_job(job))
                
            except httpx.HTTPError as e:
                log.warning("http error claiming job: %s", e)
                semaphore.release()
                await asyncio.sleep(5)
            except Exception:
                log.exception("unexpected error in worker loop")
                semaphore.release()
                await asyncio.sleep(5)


def _report_job(job_id: int, user_id: str, gateway_url: str, ok: bool, error: Optional[str] = None, track_hash: Optional[str] = None,
                result: Optional[dict] = None):
    """Flip the job's terminal state on the gateway (which owns the DB)."""
    try:
        url = f"{gateway_url.rstrip('/')}/internal/jobs/{job_id}"
        headers = {"X-User-Id": user_id}
        if INTERNAL_API_KEY:
            headers["X-Internal-Key"] = INTERNAL_API_KEY
        # The hash lets clients go from their download to the track it became.
        if track_hash:
            result = {"hash": track_hash}
        httpx.post(url, json={"ok": ok, "error": error, "result": result}, headers=headers, timeout=30.0)
    except Exception:
        log.exception("failed to report job %s", job_id)


def _internal_headers(user_id: str) -> dict:
    headers = {"X-User-Id": user_id}
    if INTERNAL_API_KEY:
        headers["X-Internal-Key"] = INTERNAL_API_KEY
    return headers


def _upload(path: str, title: str, artist: str, user_id: str, gateway_url: str) -> Optional[str]:
    """Hand a downloaded file to the gateway, which stores and analyzes it; its hash."""
    mime = mimetypes.guess_type(path)[0] or "application/octet-stream"
    with open(path, "rb") as f:
        files = {
            "file": (os.path.basename(path), f, mime),
            "title": (None, title),
            "artist": (None, artist),
        }
        log.info("uploading %r to gateway", title)
        # An original WAV can be over 100 MB.
        res = httpx.post(f"{gateway_url.rstrip('/')}/ingest/upload", files=files,
                         headers=_internal_headers(user_id), timeout=300.0)
    if res.status_code >= 400:
        log.error("upload rejected %s: %s", res.status_code, res.text)
    res.raise_for_status()
    log.info("ingested %r, gateway returned %s", title, res.status_code)
    return res.json().get("hash")


# ---- SoundCloud (M25) -------------------------------------------------------------

def _soundcloud_session(user_id: str, options: Optional[dict] = None) -> soundcloud.Session:
    """yt-dlp signed in as the user, or SignIn after telling the gateway why."""
    res = httpx.get(f"{GATEWAY_URL.rstrip('/')}/internal/soundcloud/session",
                    headers=_internal_headers(user_id), timeout=10.0)
    if res.status_code == 404:
        raise soundcloud.SignIn("no SoundCloud session")
    res.raise_for_status()
    try:
        return soundcloud.Session(res.json().get("token"), {"logger": _YTDLP_LOGGER, **(options or {})})
    except soundcloud.SignIn:
        httpx.post(f"{GATEWAY_URL.rstrip('/')}/internal/soundcloud/expired",
                   headers=_internal_headers(user_id), timeout=10.0)
        raise


def _wait_original_turn(user_id: str):
    """Block until this account may ask for another original file: the gateway
    hands out turns for every pod, so the account stays under SoundCloud's limit."""
    res = httpx.post(f"{GATEWAY_URL.rstrip('/')}/internal/soundcloud/original-turn",
                     headers=_internal_headers(user_id), timeout=10.0)
    res.raise_for_status()
    at = datetime.fromisoformat(res.json()["at"].replace("Z", "+00:00"))
    wait = (at - datetime.now(timezone.utc)).total_seconds()
    if wait > 0:
        log.info("waiting %.1fs for the next SoundCloud original", wait)
        time.sleep(min(wait, 600.0))


def _process_soundcloud(url: str, user_id: str, job_id: int, gateway_url: str):
    """(success, permanent, error, hash), as process_yt_dlp_once answers."""
    job_tmp = os.path.join(tempfile.gettempdir(), f"soundcloud-{job_id}-{uuid.uuid4().hex[:8]}")
    os.makedirs(job_tmp, exist_ok=True)
    try:
        path, title, artist = soundcloud.download(
            lambda options: _soundcloud_session(user_id, options), url, job_tmp,
            lambda: _wait_original_turn(user_id))
        return (True, False, "", _upload(path, title, artist, user_id, gateway_url))
    except soundcloud.SignIn:
        return (False, True, "SoundCloud: sign in again in the app", None)
    except soundcloud.NotDownloadable as e:
        return (False, True, str(e), None)
    except Exception as e:
        err_str = str(e)
        permanent = "DRM protected" in err_str or "HTTP Error 404" in err_str
        return (False, permanent, err_str, None)
    finally:
        shutil.rmtree(job_tmp, ignore_errors=True)


def process_yt_dlp_once(url: str, user_id: str, job_id: int, target_gateway_url: str, match: Optional[dict] = None):
    if not match and soundcloud.is_track(url):
        return _process_soundcloud(url, user_id, job_id, target_gateway_url)
    job_tmp = os.path.join(tempfile.gettempdir(), f"ytdlp-{job_id}-{uuid.uuid4().hex[:8]}")
    os.makedirs(job_tmp, exist_ok=True)
    
    client_mixes = [
        ['web_embedded', 'default', 'mweb', 'web'],
        ['mweb', 'web_embedded', 'default', 'android'],
        ['default', 'web_embedded', 'web', 'mweb'],
        ['android', 'ios', 'web_embedded', 'default']
    ]
    chosen_clients = random.choice(client_mixes)
    
    try:
        cookie_file = os.path.join(job_tmp, "cookies.txt")
        headers = {"X-User-Id": user_id}
        if INTERNAL_API_KEY:
            headers["X-Internal-Key"] = INTERNAL_API_KEY

        try:
            cookie_res = httpx.get(f"{target_gateway_url.rstrip('/')}/auth/youtube/cookies", headers=headers, timeout=10.0)
            if cookie_res.status_code == 200:
                cookies_txt = cookie_res.json().get("cookies_txt", "")
                if cookies_txt:
                    with open(cookie_file, "w") as f:
                        f.write(cookies_txt)
                    log.info("loaded cookies for user %s", user_id)
        except Exception as e:
            log.warning("failed to fetch cookies: %s", e)

        ydl_opts = {
            'force_ipv4': True,
            'format': 'bestaudio/best',
            'outtmpl': '%(id)s.%(ext)s',
            'paths': {'home': job_tmp, 'temp': job_tmp},
            'cookiefile': cookie_file,
            'postprocessors': [{
                'key': 'FFmpegExtractAudio',
                'preferredcodec': 'mp3',
                'preferredquality': '320',
            }],
            # `quiet`/`no_warnings` stay off so extraction and destination
            # lines still reach the logger; `verbose` is not set, since its
            # [debug] firehose was the bulk of this pod's log volume (it is
            # still reachable per-pod with LOG_LEVEL=DEBUG).
            'quiet': False,
            'no_warnings': False,
            'logger': _YTDLP_LOGGER,
            # Progress ticks are redrawn continuously; through a logger each
            # redraw becomes its own line, so a single download would be
            # thousands of them.
            'noprogress': True,
            'impersonate': ImpersonateTarget.from_str('chrome'),
                # Fetch a GVS PO token from the bgutil sidecar so YouTube authorizes
                # the media download (this is the fix for the 403). base_url matches
                # the plugin default, set explicitly so it's greppable + overridable.
            'extractor_args': {
                'youtube': {'player_client': chosen_clients},
                'youtubepot-bgutilhttp': {'base_url': [POT_PROVIDER_URL]},
            },
        }

        with yt_dlp.YoutubeDL(ydl_opts) as ydl:
            if match:
                wanted = spotify.Wanted.of(match)
                mp3_filename = _find_on_youtube(ydl, wanted, job_tmp)
                # Spotify's names are the label's; YouTube's are often a channel's.
                title = wanted.title
                artist = ", ".join(wanted.artists) or "Unknown Artist"
            else:
                info = ydl.extract_info(url, download=True)
                mp3_filename = _mp3_of(ydl, info)
                title = info.get("title") or info.get("track") or "Unknown Title"
                artist = info.get("artist") or info.get("uploader") or "Unknown Artist"

            if not os.path.exists(mp3_filename):
                raise RuntimeError(f"MP3 file was not created at {mp3_filename}")

            try:
                track_hash = _upload(mp3_filename, title, artist, user_id, target_gateway_url)
            finally:
                if os.path.exists(mp3_filename):
                    os.remove(mp3_filename)

        # Upload refreshed cookies back to gateway
        if os.path.exists(cookie_file):
            try:
                with open(cookie_file, "r") as f:
                    new_cookies = f.read()
                httpx.post(f"{target_gateway_url.rstrip('/')}/auth/youtube/cookies", json={"cookies_txt": new_cookies}, headers=headers, timeout=10.0)
                log.info("updated cookies for user %s", user_id)
            except Exception as e:
                log.warning("failed to update cookies: %s", e)

        return (True, False, "", track_hash)

    except spotify.NotOnYouTube as e:
        return (False, True, str(e), None)

    except Exception as e:
        err_str = str(e)
        permanent = (
            "Video unavailable" in err_str
            or "Private video" in err_str
            or "Sign in to confirm your age" in err_str
            or "Sign in to confirm you're not a bot" in err_str
        )
        return (False, permanent, err_str, None)

    finally:
        shutil.rmtree(job_tmp, ignore_errors=True)


# ---- which video a Spotify track is, before anything is downloaded ----------------

CHECKS_AT_ONCE = int(os.getenv("CHECKS_AT_ONCE", "2"))


async def check_worker_loop():
    """Claims youtube_check jobs: for a Spotify track, which video is the recording."""
    claim_url = f"{GATEWAY_URL.rstrip('/')}/internal/jobs/claim"
    headers = {"X-Internal-Key": INTERNAL_API_KEY} if INTERNAL_API_KEY else {}
    running = asyncio.Semaphore(CHECKS_AT_ONCE)

    async def handle(job):
        try:
            payload = job["payload"]
            with tracer.start_as_current_span("youtube-check-job", attributes={"job.id": job["id"]}):
                for attempt in range(3):
                    outcome = await to_thread.run_sync(check_once, payload["match"], job["id"])
                    if outcome is not None:
                        _report_job(job["id"], payload["user_id"], GATEWAY_URL, ok=True, result=outcome)
                        return
                    await asyncio.sleep(random.uniform(5, 30) * (attempt + 1))
                _report_job(job["id"], payload["user_id"], GATEWAY_URL, ok=False, error="YouTube could not be heard")
        finally:
            running.release()

    async with httpx.AsyncClient(timeout=30.0) as client:
        while True:
            await running.acquire()
            try:
                res = await client.post(claim_url, json={"kind": "youtube_check", "lease_secs": 1800}, headers=headers)
                if res.status_code == 204:
                    running.release()
                    await asyncio.sleep(5)
                    continue
                res.raise_for_status()
                asyncio.create_task(handle(res.json()))
            except Exception:
                log.exception("could not claim a check")
                running.release()
                await asyncio.sleep(5)


def check_once(match: dict, job_id: int) -> Optional[dict]:
    """What was heard, and the video that is the recording if one is. None: try again later."""
    job_tmp = os.path.join(tempfile.gettempdir(), f"ytcheck-{job_id}-{uuid.uuid4().hex[:8]}")
    os.makedirs(job_tmp, exist_ok=True)
    heard = []
    try:
        opts = {
            "force_ipv4": True,
            # Heard, not kept: the audio as YouTube has it, without converting it.
            "format": "bestaudio/best",
            "outtmpl": "%(id)s.%(ext)s",
            "paths": {"home": job_tmp, "temp": job_tmp},
            "quiet": False, "no_warnings": False, "noprogress": True, "logger": _YTDLP_LOGGER,
            "impersonate": ImpersonateTarget.from_str("chrome"),
            "extractor_args": {"youtubepot-bgutilhttp": {"base_url": [POT_PROVIDER_URL]}},
        }
        with yt_dlp.YoutubeDL(opts) as ydl:
            try:
                candidate, path = _find_on_youtube(ydl, spotify.Wanted.of(match), job_tmp, heard, convert=False)
                found = candidate["id"]
            except spotify.NotOnYouTube:
                found = None
        return {"found": found, "heard": heard}
    except Exception as e:  # noqa: BLE001 - YouTube refusing for now
        log.warning("check %s failed: %s", job_id, e)
        return None
    finally:
        shutil.rmtree(job_tmp, ignore_errors=True)


def _mp3_of(ydl, info) -> str:
    return os.path.splitext(ydl.prepare_filename(info))[0] + ".mp3"


def _find_on_youtube(ydl, wanted: "spotify.Wanted", job_tmp: str, heard: Optional[list] = None, convert: bool = True):
    """The MP3 of the video that is the Spotify recording, downloaded with `ydl`.

    With `convert` false, the candidate and the file as downloaded, unconverted.
    """
    def fetch(video_id: str) -> str:
        info = ydl.extract_info(f"https://www.youtube.com/watch?v={video_id}", download=True)
        return _mp3_of(ydl, info) if convert else ydl.prepare_filename(info)

    if wanted.video_id:
        # Already heard, and chosen: only to be downloaded.
        return fetch(wanted.video_id)

    preview = None
    if wanted.preview_url:
        path = os.path.join(job_tmp, "preview.mp3")
        res = httpx.get(wanted.preview_url, timeout=30.0)
        res.raise_for_status()
        with open(path, "wb") as f:
            f.write(res.content)
        preview = spotify.features(path)
        os.remove(path)

    query = urllib.parse.quote(wanted.query)
    pages = {
        # Its songs section: the labels' own uploads, with artist and length.
        "music": f"https://music.youtube.com/search?q={query}#songs",
        "video": f"ytsearch5:{wanted.query}",
    }

    def search(where: str) -> list:
        flat_opts = {"extract_flat": True, "quiet": True, "no_warnings": True, "logger": _YTDLP_LOGGER, "force_ipv4": True}
        with yt_dlp.YoutubeDL(flat_opts) as flat:
            entries = flat.extract_info(pages[where], download=False).get("entries") or []
        found = []
        for entry in entries[:4]:
            if not entry or not re.fullmatch(r"[A-Za-z0-9_-]{11}", entry.get("id") or ""):
                continue
            host = "music.youtube.com" if where == "music" else "www.youtube.com"
            try:
                i = ydl.extract_info(f"https://{host}/watch?v={entry['id']}", download=False)
            except yt_dlp.utils.DownloadError as e:
                log.warning("could not read candidate %s: %s", entry["id"], e)
                continue
            found.append({
                "id": entry["id"],
                "title": i.get("track") or i.get("title"),
                "artists": i.get("artists") or ([i["artist"]] if i.get("artist") else []),
                "channel": i.get("channel") or "",
                "secs": i.get("duration"),
                # The sound as YouTube has it: what a download is made from.
                "codec": i.get("acodec"),
                "kbps": round(i["abr"]) if i.get("abr") else None,
            })
        return found

    candidate, path = spotify.find(wanted, search, fetch, preview, heard)
    log.info("spotify track %r is video %s", wanted.title, candidate["id"])
    return path if convert else (candidate, path)


@app.get("/spotify/playlist")
async def spotify_playlist(url: str, x_internal_key: Optional[str] = Header(None)):
    return await _answer(x_internal_key, _spotify_playlist, url)


def _spotify_playlist(url: str) -> dict:
    # Rebuilt from its id: this service can reach the inside of the cluster.
    list_id = spotify.playlist_id(url)
    if not list_id:
        raise HTTPException(status_code=400, detail="Not a Spotify playlist link")
    try:
        return spotify.read_playlist(list_id)
    except urllib.error.HTTPError as e:
        raise HTTPException(status_code=404 if e.code in (400, 404) else 502, detail="Spotify refused")
    except ValueError:
        # Private playlists show no tracks to the embed page.
        raise HTTPException(status_code=404, detail="No tracks")


@app.get("/health")
async def health():
    return {"status": "ok"}


# Someone is waiting for these answers, so they don't queue behind the downloads,
# which hold the default limiter's threads for minutes.
_interactive = CapacityLimiter(4)


async def _answer(x_internal_key: Optional[str], question, *args):
    if INTERNAL_API_KEY and x_internal_key != INTERNAL_API_KEY:
        raise HTTPException(status_code=401, detail="Invalid internal key")
    return await to_thread.run_sync(question, *args, limiter=_interactive)


@app.get("/search")
async def search_yt_dlp(q: str, limit: int = 10, x_internal_key: Optional[str] = Header(None)):
    return await _answer(x_internal_key, _search, q, limit)


@app.get("/playlist")
async def playlist(url: str, x_user_id: str = Header(), x_internal_key: Optional[str] = Header(None)):
    return await _answer(x_internal_key, _playlist, url, x_user_id)


@app.get("/my-playlists")
async def my_playlists(x_user_id: str = Header(), x_internal_key: Optional[str] = Header(None)):
    return await _answer(x_internal_key, _my_playlists, x_user_id)


def _soundcloud_read(user_id: str, question):
    """Ask SoundCloud as the user: 412 if they must sign in, 400 for a link that is
    not what was asked for, 404 if it is not there for them."""
    try:
        return question(_soundcloud_session(user_id))
    except soundcloud.SignIn:
        raise HTTPException(status_code=412, detail="Sign in to SoundCloud")
    except ValueError as e:
        raise HTTPException(status_code=400, detail=str(e))
    except yt_dlp.utils.ExtractorError as e:
        log.warning("SoundCloud refused: %s", e)
        status = 404 if "404" in str(e) or "403" in str(e) else 502
        raise HTTPException(status_code=status, detail="SoundCloud refused")


@app.get("/soundcloud/likes")
async def soundcloud_likes(x_user_id: str = Header(), next: Optional[str] = None,
                           x_internal_key: Optional[str] = Header(None)):
    return await _answer(x_internal_key, _soundcloud_read, x_user_id, lambda s: s.likes(next))


@app.get("/soundcloud/playlists")
async def soundcloud_playlists(x_user_id: str = Header(), x_internal_key: Optional[str] = Header(None)):
    return await _answer(x_internal_key, _soundcloud_read, x_user_id, lambda s: s.playlists())


@app.get("/soundcloud/playlist")
async def soundcloud_playlist(url: str, x_user_id: str = Header(), x_internal_key: Optional[str] = Header(None)):
    if not (soundcloud.LINK.fullmatch(url) or soundcloud.SHORT_LINK.fullmatch(url)):
        raise HTTPException(status_code=400, detail="Not a SoundCloud link")
    return await _answer(x_internal_key, _soundcloud_read, x_user_id, lambda s: s.playlist(url))


@app.get("/soundcloud/search")
async def soundcloud_search(q: str, x_user_id: str = Header(), next: Optional[str] = None,
                            x_internal_key: Optional[str] = Header(None)):
    return await _answer(x_internal_key, _soundcloud_read, x_user_id, lambda s: s.search(q, next))


def _video(entry: dict) -> dict:
    vid = entry.get("id")
    url = entry.get("url") or entry.get("webpage_url")
    if not url and vid:
        url = f"https://www.youtube.com/watch?v={vid}"
    return {
        "title": entry.get("title") or "Unknown Title",
        "url": url or "",
        "duration_secs": int(entry.get("duration")) if entry.get("duration") is not None else None,
        "uploader": entry.get("uploader") or "Unknown",
        "thumbnail": entry.get("thumbnail"),
        "video_id": vid or "",
    }


def _search(q: str, limit: int):
    ydl_opts = {"extract_flat": True, "quiet": True, "no_warnings": True, "logger": _YTDLP_LOGGER}
    with yt_dlp.YoutubeDL(ydl_opts) as ydl:
        try:
            info = ydl.extract_info(f"ytsearch{limit}:{q}", download=False)
            return [_video(entry) for entry in info.get("entries", [])]
        except Exception:
            log.exception("search error")
            raise HTTPException(status_code=500, detail="Search failed")


MAX_PLAYLIST_VIDEOS = 1000
# A mix ("RD...") is made up by YouTube as it is read, and never ends.
MAX_MIX_VIDEOS = 100


def _read_as_user(url: str, user_id: str, limit: int) -> dict:
    """What a YouTube page lists, as the user sees it, without opening each item."""
    headers = {"X-User-Id": user_id}
    if INTERNAL_API_KEY:
        headers["X-Internal-Key"] = INTERNAL_API_KEY
    cookies_url = f"{GATEWAY_URL.rstrip('/')}/auth/youtube/cookies"

    with tempfile.TemporaryDirectory(prefix="ytdlp-read-") as tmp:
        ydl_opts = {
            "extract_flat": True,
            "playlistend": limit,
            "quiet": True,
            "no_warnings": True,
            "logger": _YTDLP_LOGGER,
        }
        cookies_txt = None
        res = httpx.get(cookies_url, headers=headers, timeout=10.0)
        if res.status_code == 200 and res.json().get("cookies_txt"):
            cookies_txt = res.json()["cookies_txt"]
            ydl_opts["cookiefile"] = os.path.join(tmp, "cookies.txt")
            with open(ydl_opts["cookiefile"], "w") as f:
                f.write(cookies_txt)
        try:
            with yt_dlp.YoutubeDL(ydl_opts) as ydl:
                info = ydl.sanitize_info(ydl.extract_info(url, download=False))
        except yt_dlp.utils.DownloadError as e:
            log.warning("could not read %s: %s", url, e)
            raise HTTPException(status_code=_read_failure(url, str(e)), detail="YouTube refused")

        # YouTube may have rotated them; the old ones would then stop working.
        if cookies_txt:
            try:
                with open(ydl_opts["cookiefile"]) as f:
                    rotated = f.read()
                if rotated != cookies_txt:
                    httpx.post(cookies_url, json={"cookies_txt": rotated}, headers=headers, timeout=10.0)
            except Exception as e:
                log.warning("failed to update cookies: %s", e)
    return info or {}


def _read_failure(url: str, message: str) -> int:
    """412: the user has to sign in. 404: there is nothing there for this user."""
    text = message.lower()
    # Watch later and liked videos: everyone has them, so "does not exist" is how
    # YouTube says it doesn't know who is asking.
    if url.endswith(("list=WL", "list=LL")):
        return 412
    if any(s in text for s in ("error 401", "sign in", "log in", "login", "logged in", "cookies", "authenticat")):
        return 412
    if any(s in text for s in ("does not exist", "unavailable", "private", "not available", "unviewable")):
        return 404
    return 502


def _playlist(url: str, user_id: str) -> dict:
    # Rebuilt from its id: yt-dlp would fetch any address it is given, and this
    # service can reach the inside of the cluster.
    found = re.search(r"[?&]list=([A-Za-z0-9_-]{2,80})", url)
    if not found:
        raise HTTPException(status_code=400, detail="Not a playlist link")
    list_id = found[1]
    clean = f"https://www.youtube.com/playlist?list={list_id}"
    limit = MAX_PLAYLIST_VIDEOS
    if list_id.startswith("RD"):
        # Mixes have no page of their own, only a place next to a video.
        video = re.search(r"(?:[?&]v=|youtu\.be/)([A-Za-z0-9_-]{11})", url)
        seed = video[1] if video else list_id[-11:]
        clean = f"https://www.youtube.com/watch?v={seed}&list={list_id}"
        limit = MAX_MIX_VIDEOS
    info = _read_as_user(clean, user_id, limit)
    return {
        "title": info.get("title") or "YouTube",
        "url": clean,
        # Deleted and private videos stay listed, with neither length nor sound.
        "entries": [
            _video(e) for e in info.get("entries") or []
            if e and e.get("id") and e.get("title") not in ("[Private video]", "[Deleted video]")
        ],
    }


def _my_playlists(user_id: str) -> list:
    info = _read_as_user("https://www.youtube.com/feed/playlists", user_id, 200)
    playlists = [
        {
            "title": e.get("title") or "YouTube",
            "url": f"https://www.youtube.com/playlist?list={e['id']}",
            "entry_count": e.get("playlist_count"),
        }
        for e in info.get("entries") or []
        if e and e.get("id") and "list=" in (e.get("url") or "")
    ]
    if not playlists:
        # Signed out, the page is there but empty; signed in, it always has at
        # least the liked videos.
        raise HTTPException(status_code=412, detail="Not signed in")
    return playlists