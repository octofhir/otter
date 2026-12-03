"""Prepare a Unicode HTTP GET workload and its independent response-byte oracle."""
import hashlib
import json
import shutil
from pathlib import Path

from run import Request, digest


def prepare_catalog(path, work):
    data = json.loads(path.read_bytes())
    if not isinstance(data, dict) or not data or not all(isinstance(v, str) for v in data.values()):
        raise ValueError("Catalog must be a nonempty JSON object with string values")
    messages = [{"key": key, "message": message} for key, message in data.items()]
    def wire(document):
        return json.dumps(document, ensure_ascii=False, separators=(",", ":")).encode()

    (work / "catalog-data.json").write_bytes(wire(messages))
    shutil.copyfile(Path(__file__).with_name("catalog.cjs"), work / "catalog.cjs")
    pages = [{"offset": start, "total": len(messages), "records": messages[start:start + 64]}
             for start in range(0, len(messages), 64)]

    def request(url, body):
        return Request("GET", url, None, digest(200, body), 200, hashlib.sha256(wire(body)).hexdigest())

    indices = [i * len(pages) // 20 for i in range(20)]
    return {"catalog": [request(f"/messages/{i}", pages[i]) for i in indices]}
