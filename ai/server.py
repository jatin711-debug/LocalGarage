"""Local model server for LocalGarage: embeddings and face detection.

/v1/embeddings is OpenAI-compatible and runs google/embeddinggemma-2.
/v1/faces finds faces with YuNet and describes each one with SFace.

Run setup.sh or setup.ps1 first. The server only uses the files they verified and
never goes online. It listens on 127.0.0.1 unless LG_AI_HOST says otherwise.

  LG_AI_HOST     address to listen on; anything but loopback needs LG_AI_API_KEY
  LG_AI_PORT     port to listen on (default 8081)
  LG_AI_API_KEY  if set, every request except /health must carry it as a bearer token

`python server.py --check` loads the models, tests them and exits.
"""

import base64
import hmac
import io
import json
import os
import re
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

os.environ["HF_HUB_OFFLINE"] = "1"
os.environ.setdefault("OPENCV_LOG_LEVEL", "ERROR")

import cv2
import numpy as np
import torch
from PIL import Image
from sentence_transformers import SentenceTransformer

from models import MODELS, model_dir

HOST = os.environ.get("LG_AI_HOST") or "127.0.0.1"
PORT = int(os.environ.get("LG_AI_PORT") or 8081)
API_KEY = os.environ.get("LG_AI_API_KEY") or ""
MODEL = MODELS["embedder"]["repo"]
MAX_BODY = 32 * 1024 * 1024
DATA_URI = re.compile(r"^data:image/[a-zA-Z0-9.+-]+;base64,")

if HOST not in ("127.0.0.1", "localhost", "::1") and not API_KEY:
    sys.exit("Set LG_AI_API_KEY before listening on an address other machines can reach.")


def face_model(name):
    return os.path.join(model_dir(name), next(iter(MODELS[name]["files"])))


device = "cuda" if torch.cuda.is_available() else "cpu"
# Gemma overflows in float16, so older GPUs without bfloat16 use float32.
dtype = torch.bfloat16 if device == "cuda" and torch.cuda.is_bf16_supported() else torch.float32
started = time.time()
model = SentenceTransformer(
    model_dir("embedder"),
    device=device,
    model_kwargs={"dtype": dtype},
    config_kwargs={"audio_config": None},  # text + vision only
)
lock = threading.Lock()


def decode(item):
    if not isinstance(item, str):
        raise ValueError("each input must be a string")
    match = DATA_URI.match(item)
    if not match:
        return item
    raw = base64.b64decode(item[match.end():], validate=True)
    return Image.open(io.BytesIO(raw)).convert("RGB")


def embed(items):
    # One at a time under a lock: keeps peak memory low on a 4 GB GPU.
    out = []
    with lock, torch.inference_mode():
        for item in items:
            vec = model.encode(item, normalize_embeddings=True, show_progress_bar=False)
            out.append([float(x) for x in vec])
    return out


FACE_MIN_SCORE = 0.8
# YuNet misses close-up faces at full size and small faces at reduced size.
FACE_EDGES = (1600, 640)
detector = cv2.FaceDetectorYN.create(
    face_model("face_detector"), "", (320, 320), FACE_MIN_SCORE, 0.3, 1000)
recognizer = cv2.FaceRecognizerSF.create(face_model("face_recognizer"), "")
face_lock = threading.Lock()


class Unprocessable(Exception):
    """This image can never be processed, so the caller should not retry."""


def overlap(a, b):
    w = min(a[0] + a[2], b[0] + b[2]) - max(a[0], b[0])
    h = min(a[1] + a[3], b[1] + b[3]) - max(a[1], b[1])
    inter = max(0.0, w) * max(0.0, h)
    return inter / (a[2] * a[3] + b[2] * b[3] - inter)


def find_faces(uri):
    match = DATA_URI.match(uri)
    if not match:
        raise ValueError("image must be a base64 data:image/ URI")
    raw = np.frombuffer(base64.b64decode(uri[match.end():], validate=True), np.uint8)
    img = cv2.imdecode(raw, cv2.IMREAD_COLOR | cv2.IMREAD_IGNORE_ORIENTATION)
    if img is None:
        raise Unprocessable("cannot decode image")
    height, width = img.shape[:2]
    longest = max(height, width)
    found = []
    with face_lock:
        for edge in sorted({min(edge, longest) for edge in FACE_EDGES}, reverse=True):
            scale = edge / longest
            size = (max(1, round(width * scale)), max(1, round(height * scale)))
            view = img if scale == 1 else cv2.resize(img, size, interpolation=cv2.INTER_AREA)
            detector.setInputSize(size)
            _, rows = detector.detect(view)
            for row in rows if rows is not None else ():
                row = row.copy()
                # x, y, w, h and five landmarks, back in full-size pixels.
                row[0:14:2] *= width / size[0]
                row[1:14:2] *= height / size[1]
                found.append(row)
        found.sort(key=lambda row: -row[14])
        kept = []
        for row in found:
            if row[2] > 0 and row[3] > 0 and all(overlap(row, k) < 0.4 for k in kept):
                kept.append(row)
        return [{
            "box": [float(row[0] / width), float(row[1] / height),
                    float(row[2] / width), float(row[3] / height)],
            "score": float(row[14]),
            "embedding": recognizer.feature(recognizer.alignCrop(img, row)).flatten().tolist(),
        } for row in kept]


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def reply(self, status, payload):
        body = json.dumps(payload).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        if self.path == "/health":
            self.reply(200, {"status": "ok", "model": MODEL, "device": device})
        else:
            self.reply(404, {"error": "not found"})

    def authorized(self):
        given = self.headers.get("Authorization") or ""
        return not API_KEY or hmac.compare_digest(given.encode(), f"Bearer {API_KEY}".encode())

    def do_POST(self):
        if not self.authorized():
            self.close_connection = True
            return self.reply(401, {"error": "missing or wrong API key"})
        length = int(self.headers.get("Content-Length") or 0)
        if length <= 0 or length > MAX_BODY:
            self.close_connection = True
            return self.reply(413, {"error": "missing or oversized body"})
        body = self.rfile.read(length)
        if self.path == "/v1/faces":
            try:
                return self.reply(200, {"faces": find_faces(json.loads(body)["image"])})
            except Unprocessable as exc:
                return self.reply(422, {"error": str(exc)})
            except (KeyError, TypeError, ValueError) as exc:
                return self.reply(400, {"error": f"bad request: {exc}"})
            except Exception as exc:
                print(f"face detection failed: {exc!r}", flush=True)
                return self.reply(500, {"error": "face detection failed"})
        if self.path != "/v1/embeddings":
            return self.reply(404, {"error": "not found"})
        try:
            inputs = json.loads(body)["input"]
            items = [decode(i) for i in (inputs if isinstance(inputs, list) else [inputs])]
        except Exception as exc:
            return self.reply(400, {"error": f"bad request: {exc}"})
        try:
            vectors = embed(items)
        except Exception as exc:
            print(f"embed failed: {exc!r}", flush=True)
            return self.reply(500, {"error": f"embedding failed: {exc}"})
        self.reply(200, {
            "object": "list",
            "model": MODEL,
            "data": [{"object": "embedding", "index": i, "embedding": v}
                     for i, v in enumerate(vectors)],
        })

    def log_message(self, fmt, *args):
        print(f"{self.log_date_time_string()} {fmt % args}", flush=True)


def self_test():
    """Check that the models give sensible answers, not just that they load."""
    red = Image.new("RGB", (64, 64), (220, 20, 20))
    image, right, wrong = embed([red, "a plain red square", "a receipt from a grocery shop"])
    score = lambda a, b: sum(x * y for x, y in zip(a, b))
    if len(image) != 768 or score(image, right) <= score(image, wrong):
        sys.exit("The embedding model gives wrong answers on this machine.")
    blank = np.full((480, 640, 3), 127, np.uint8)
    uri = "data:image/png;base64," + base64.b64encode(cv2.imencode(".png", blank)[1]).decode()
    if find_faces(uri) or recognizer.feature(blank[:112, :112]).shape != (1, 128):
        sys.exit("The face models give wrong answers on this machine.")


if __name__ == "__main__":
    where = torch.cuda.get_device_name() if device == "cuda" else "CPU"
    if "--check" in sys.argv[1:]:
        self_test()
        print(f"All models work on: {where}")
        sys.exit()
    embed(["warm up"])
    server = ThreadingHTTPServer((HOST, PORT), Handler)
    print(f"Ready on http://{HOST}:{PORT} using {where} "
          f"({time.time() - started:.0f}s to load). Press Ctrl+C to stop.", flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
