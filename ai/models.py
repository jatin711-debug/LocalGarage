"""Download the pinned models and check every file against models.json.

Files go in the normal Hugging Face cache, so models that are already there are
not downloaded again. Run directly to download and verify; the server imports
`model_dir` and never touches the network.
"""

import hashlib
import json
import os
import sys

MANIFEST = os.path.join(os.path.dirname(os.path.abspath(__file__)), "models.json")
with open(MANIFEST, encoding="utf-8") as handle:
    MODELS = json.load(handle)


def model_dir(name, offline=True, force=False):
    import httpx2
    from huggingface_hub import snapshot_download
    from huggingface_hub.errors import LocalEntryNotFoundError

    spec = MODELS[name]
    try:
        return snapshot_download(
            spec["repo"],
            revision=spec["revision"],
            allow_patterns=list(spec["files"]),
            local_files_only=offline,
            force_download=force,
        )
    except (LocalEntryNotFoundError, httpx2.TransportError):
        if offline:
            sys.exit(f"The model {spec['repo']} is missing. Run setup.sh or setup.ps1 first.")
        sys.exit(f"Could not download {spec['repo']}. Check the internet connection.")


def mismatched(name, directory):
    bad = []
    for path, expected in MODELS[name]["files"].items():
        full = os.path.join(directory, *path.split("/"))
        if not os.path.isfile(full):
            bad.append(path)
            continue
        with open(full, "rb") as handle:
            if hashlib.file_digest(handle, "sha256").hexdigest() != expected:
                bad.append(path)
    return bad


def main():
    for name, spec in MODELS.items():
        print(f"{spec['repo']} ({spec['license']})", flush=True)
        directory = model_dir(name, offline=False)
        bad = mismatched(name, directory)
        if bad:
            print(f"  damaged or missing: {', '.join(bad)}; downloading again", flush=True)
            directory = model_dir(name, offline=False, force=True)
            bad = mismatched(name, directory)
        if bad:
            sys.exit(f"  checksum mismatch, refusing to use: {', '.join(bad)}")
        print(f"  verified {len(spec['files'])} file(s)", flush=True)


if __name__ == "__main__":
    main()
