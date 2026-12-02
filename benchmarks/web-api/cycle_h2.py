"""Synchronous single-stream h2c client for the flight API (h2 4.3)."""
import socket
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
