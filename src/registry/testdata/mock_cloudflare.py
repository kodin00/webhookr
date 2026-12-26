"""The three Cloudflare DNS calls lego makes, forwarded to pebble-challtestsrv.

Also a DNS server that knows only where the zone starts, which lego looks up
and challtestsrv does not answer.
"""
import json
import socket
import sys
import threading
import urllib.request
from http.server import BaseHTTPRequestHandler, HTTPServer

TOKEN = "Bearer cf-test-token-0123456789"
records = {}


def dns(path, body):
    request = urllib.request.Request(
        "http://127.0.0.1:8055" + path, json.dumps(body).encode(), method="POST"
    )
    urllib.request.urlopen(request).read()


class Handler(BaseHTTPRequestHandler):
    def reply(self, result, status=200):
        body = json.dumps(
            {"success": status == 200, "errors": [], "messages": [], "result": result}
        ).encode()
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def allowed(self):
        if self.headers.get("authorization") == TOKEN:
            return True
        self.reply(None, 403)
        return False

    def do_GET(self):
        if self.allowed():
            self.reply([{"id": "z1", "name": "whr.test", "status": "active"}])

    def do_POST(self):
        size = int(self.headers.get("content-length", 0))
        record = json.loads(self.rfile.read(size))
        if self.allowed():
            name = record["name"].rstrip(".") + "."
            record["id"] = f"r{len(records)}"
            records[record["id"]] = name
            dns("/set-txt", {"host": name, "value": record["content"].strip('"')})
            self.reply(record)

    def do_DELETE(self):
        if self.allowed():
            key = self.path.rsplit("/", 1)[1]
            dns("/clear-txt", {"host": records.pop(key)})
            self.reply({"id": key})


def zone_dns(port):
    server = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    server.bind(("127.0.0.1", port))
    apex = b"\x03whr\x04test\x00"
    while True:
        query, client = server.recvfrom(4096)
        end = query.index(b"\x00", 12) + 1
        found = query[12:end].lower() == apex and query[end : end + 2] == b"\x00\x06"
        soa = apex + apex + b"\x00\x00\x00\x01" * 5
        answer = b"\xc0\x0c\x00\x06\x00\x01\x00\x00\x00\x01"
        answer += len(soa).to_bytes(2, "big") + soa
        head = query[:2] + b"\x81\x80\x00\x01" + (b"\x00\x01" if found else b"\x00\x00")
        body = query[12 : end + 4] + (answer if found else b"")
        server.sendto(head + b"\x00\x00\x00\x00" + body, client)


threading.Thread(target=zone_dns, args=(8054,), daemon=True).start()
HTTPServer(("127.0.0.1", int(sys.argv[1])), Handler).serve_forever()
