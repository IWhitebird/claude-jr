# A fake S3 for tests of `claudejr swarm`: objects kept in memory, and only
# what the swarm uses. PUT (with If-None-Match: * or If-Match: ETAG, else 412),
# GET of an object (with ETag, Last-Modified and Date), and ListObjectsV2
# (prefix, max-keys, continuation tokens, LastModified, a Date header).
# Signatures are not checked, only that the request is signed.
#
#   python3 bench/s3mock.py PORT [REFUSE [LOSE]]   (0: any free port; the port is printed)
#
# With REFUSE, a PUT of any key containing it is answered 503 (a store failing).
# With LOSE, a PUT with If-Match of any key containing it is answered 412 (a
# hold renewed after another worker took it over).

import sys, threading, time, urllib.parse
from email.utils import formatdate
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from xml.sax.saxutils import escape

objects = {}           # (bucket, key) -> (body, etag, written at)
lock = threading.Lock()
writes = [0]
refuse = sys.argv[2] if len(sys.argv) > 2 else None
lose = sys.argv[3] if len(sys.argv) > 3 else None


def iso(t):
    return time.strftime("%Y-%m-%dT%H:%M:%S", time.gmtime(t)) + ".%03dZ" % int((t % 1) * 1000)


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def reply(self, status, body=b"", headers=()):
        self.send_response(status)
        for k, v in headers:
            self.send_header(k, v)
        self.send_header("Date", formatdate(time.time(), usegmt=True))
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def target(self):
        url = urllib.parse.urlsplit(self.path)
        parts = urllib.parse.unquote(url.path).lstrip("/").split("/", 1)
        return parts[0], parts[1] if len(parts) > 1 else "", dict(urllib.parse.parse_qsl(url.query, keep_blank_values=True))

    def signed(self):
        if not self.headers.get("Authorization", "").startswith("AWS4-HMAC-SHA256 ") or not self.headers.get("x-amz-content-sha256"):
            self.reply(403, b"<Error><Code>AccessDenied</Code></Error>")
            return False
        return True

    def do_PUT(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        if not self.signed():
            return
        bucket, key, _ = self.target()
        if refuse and refuse in key:
            return self.reply(503, b"<Error><Code>SlowDown</Code></Error>")
        with lock:
            there = objects.get((bucket, key))
            if self.headers.get("If-None-Match") == "*" and there is not None:
                return self.reply(412, b"<Error><Code>PreconditionFailed</Code></Error>")
            tag = self.headers.get("If-Match")
            if tag is not None and (there is None or there[1] != tag or (lose and lose in key)):
                return self.reply(412, b"<Error><Code>PreconditionFailed</Code></Error>")
            writes[0] += 1
            etag = '"%d"' % writes[0]
            objects[(bucket, key)] = (body, etag, time.time())
        self.reply(200, headers=[("ETag", etag)])

    def do_GET(self):
        if not self.signed():
            return
        bucket, key, query = self.target()
        if key:
            with lock:
                there = objects.get((bucket, key))
            if there is None:
                return self.reply(404, b"<Error><Code>NoSuchKey</Code></Error>")
            body, etag, at = there
            return self.reply(200, body, [("ETag", etag), ("Last-Modified", formatdate(at, usegmt=True))])
        prefix, after = query.get("prefix", ""), query.get("continuation-token", "")
        most = int(query.get("max-keys", "1000"))
        with lock:
            found = sorted((k, v) for (b, k), v in objects.items() if b == bucket and k.startswith(prefix) and k > after)
        page, more = found[:most], len(found) > most
        xml = ['<?xml version="1.0" encoding="UTF-8"?>\n<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">',
               "<IsTruncated>%s</IsTruncated>" % ("true" if more else "false")]
        for k, (body, etag, at) in page:
            xml.append("<Contents><Key>%s</Key><LastModified>%s</LastModified><ETag>%s</ETag><Size>%d</Size></Contents>"
                       % (escape(k), iso(at), escape(etag), len(body)))
        if more:
            xml.append("<NextContinuationToken>%s</NextContinuationToken>" % escape(page[-1][0]))
        xml.append("</ListBucketResult>")
        self.reply(200, "".join(xml).encode())


server = ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1]) if len(sys.argv) > 1 else 0), Handler)
server.daemon_threads = True
# With port 0 the system picks a free one; either way, say which it is.
print(server.server_address[1], flush=True)
server.serve_forever()
