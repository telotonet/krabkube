import hmac
import http.client
import json
import os
import secrets
import shutil
import ssl
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlsplit


REGISTRY = os.environ["REGISTRY_IP"]
CERT_DIR = Path("/certs")
BASIC = "Basic " + (CERT_DIR / "basic").read_text().strip()
TOKEN = secrets.token_urlsafe(24)
CA = ssl.create_default_context(cafile=CERT_DIR / "ca.pem")


class Registry(BaseHTTPRequestHandler):
    def do_GET(self):
        request = urlsplit(self.path)
        authorization = self.headers.get("Authorization", "")
        if request.path == "/token":
            query = parse_qs(request.query)
            if not hmac.compare_digest(authorization, BASIC):
                self.send_error(401)
                return
            if query.get("service") != ["krab-bench"] or query.get("scope") != [
                "repository:krab/busybox:pull"
            ]:
                self.send_error(400)
                return
            body = json.dumps({"token": TOKEN}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return

        if not hmac.compare_digest(authorization, "Bearer " + TOKEN):
            self.send_response(401)
            self.send_header(
                "WWW-Authenticate",
                f'Bearer realm="https://{REGISTRY}:5001/token",service="krab-bench"',
            )
            self.end_headers()
            return

        backend = http.client.HTTPSConnection(REGISTRY, 5000, timeout=10, context=CA)
        try:
            headers = {"Authorization": BASIC}
            if accept := self.headers.get("Accept"):
                headers["Accept"] = accept
            backend.request("GET", self.path, headers=headers)
            response = backend.getresponse()
            self.send_response(response.status)
            for name in ("Content-Type", "Content-Length", "Docker-Content-Digest"):
                if value := response.getheader(name):
                    self.send_header(name, value)
            self.end_headers()
            shutil.copyfileobj(response, self.wfile)
        finally:
            backend.close()

    def log_message(self, _format, *_args):
        return


with ThreadingHTTPServer(("0.0.0.0", 5001), Registry) as server:
    tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    tls.load_cert_chain(CERT_DIR / "tls.crt", CERT_DIR / "tls.key")
    server.socket = tls.wrap_socket(server.socket, server_side=True)
    server.serve_forever()
