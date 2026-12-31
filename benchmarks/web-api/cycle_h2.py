"""Flight API load over individual or multiplexed HTTP/2 streams."""
import base64
import json
import socket
import statistics
import subprocess
from pathlib import Path
import time

from h2.connection import H2Connection
from h2.events import DataReceived, ResponseReceived, StreamEnded, StreamReset, ConnectionTerminated


class Client:
    def __init__(self, host, port, timeout):
        self.authority = f"{host}:{port}"
        self.socket = socket.create_connection((host, port), timeout)
        self.socket.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        self.session = H2Connection()
        self.session.initiate_connection()
        self.flush()

    def flush(self):
        self.socket.sendall(self.session.data_to_send())

    def close(self):
        self.socket.close()

    def receive(self, request):
        start = time.perf_counter()
        stream = self.session.get_next_available_stream_id()
        headers = [(":method", request.method), (":path", request.path),
                   (":authority", self.authority), (":scheme", "http")]
        if request.body:
            headers.extend([("content-type", "application/json"), ("content-length", str(len(request.body)))])
        self.session.send_headers(stream, headers, end_stream=request.body is None)
        if request.body:
            self.session.send_data(stream, request.body, end_stream=True)
        self.flush()
        body = bytearray()
        status = None
        while True:
            packet = self.socket.recv(65536)
            if not packet:
                raise ConnectionError("EOF before END_STREAM")
            for event in self.session.receive_data(packet):
                if isinstance(event, ResponseReceived):
                    status = int(dict(event.headers)[b":status"])
                elif isinstance(event, DataReceived):
                    body.extend(event.data)
                    self.session.acknowledge_received_data(event.flow_controlled_length, stream)
                elif isinstance(event, StreamEnded):
                    self.flush()
                    return (time.perf_counter() - start) * 1000, status, bytes(body)
                elif isinstance(event, (StreamReset, ConnectionTerminated)):
                    raise ConnectionError(str(event))
            self.flush()


def multiplex_wave(node, port, jobs, clients, timeout):
    """Run concurrent streams on one session and check every distinct reply."""
    from run import validate

    fixtures = list(dict.fromkeys(jobs))
    indices = {request: index for index, request in enumerate(fixtures)}
    payload = dict(port=port, clients=clients, timeoutMs=timeout * 1000,
                   jobs=[indices[request] for request in jobs],
                   fixtures=[dict(method=r.method, path=r.path,
                                  body=r.body.decode() if r.body is not None else None)
                             for r in fixtures])
    try:
        result = subprocess.run([node, Path(__file__).with_name("multiplex-h2.cjs")],
                                input=json.dumps(payload), capture_output=True, text=True,
                                timeout=timeout + 3)
    except subprocess.TimeoutExpired:
        return {"status": "timeout", "error": "multiplexed client did not finish"}
    if result.returncode:
        return {"status": "error", "error": result.stderr[:2000]}
    data = json.loads(result.stdout)
    seen = set()
    for reply in data["responses"]:
        seen.add(reply["index"])
        error = validate(fixtures[reply["index"]], (0, reply["status"], base64.b64decode(reply["body"])))
        if error:
            return {"status": "wrong-result", "error": error}
    samples = sorted(data["latencies"])
    if len(samples) != len(jobs) or len(seen) != len(fixtures):
        return {"status": "error", "error": "incomplete stream sample"}
    return dict(status="ok", elapsedMs=data["elapsedMs"], requests=len(samples),
                rps=len(samples) * 1000 / data["elapsedMs"], p50Ms=statistics.median(samples),
                p95Ms=samples[(len(samples) * 95 + 99) // 100 - 1], latenciesMs=samples)
