"""The compositor's private IPC, one JSON message a line."""
import json
import select
import socket

MAX_RESPONSE = 1_048_576


def request(path, command, version=1, timeout=6):
    """Sends `command` to the socket at `path` and returns the whole response, refused or not."""
    with socket.socket(socket.AF_UNIX) as connection:
        connection.settimeout(timeout)
        connection.connect(str(path))
        connection.sendall((json.dumps(dict(version=version, command=command)) + "\n").encode())
        data = bytearray()
        while b"\n" not in data and (chunk := connection.recv(65536)):
            data.extend(chunk)
            if len(data) > MAX_RESPONSE:
                raise AssertionError("IPC response exceeds its limit")
    return json.loads(data)


class Subscription:
    """A configuration subscription, which owns the transactions made under its identity."""

    def __init__(self, path):
        self.connection = socket.socket(socket.AF_UNIX)
        self.connection.settimeout(3)
        self.connection.connect(str(path))
        self.connection.sendall(b'{"version":2,"command":{"type":"config.subscribe"}}\n')
        self.buffer = bytearray()
        while b"\n" not in self.buffer:
            chunk = self.connection.recv(65536)
            assert chunk, "subscription refused"
            self.buffer.extend(chunk)
        response = self.lines()[0]
        assert response["error"] is None, response
        self.owner = response["result"]["owner"]
        self.epoch = response["result"]["client_epoch"]
        self.sequence = 0

    def lines(self):
        """The complete messages received so far."""
        *lines, self.buffer = self.buffer.split(b"\n")
        return [json.loads(line) for line in lines]

    def drain(self):
        """Reads the waiting events, so the compositor doesn't drop a slow reader."""
        while select.select([self.connection], [], [], 0)[0]:
            chunk = self.connection.recv(65536)
            assert chunk, "subscription disconnected"
            self.buffer.extend(chunk)
        return self.lines()

    def identity(self):
        """The identity of a new transaction."""
        self.sequence += 1
        return dict(epoch=self.epoch, sequence=self.sequence)

    def close(self):
        self.connection.close()
