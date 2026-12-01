#!/usr/bin/env python3
"""A software passkey (ES256) for the integration tests: it talks to the
web UI over HTTP exactly as a browser's navigator.credentials would.

  webauthn.py STATE register BASE ORIGIN TOKEN NAME   -> prints "registered"
  webauthn.py STATE login BASE ORIGIN                 -> prints the cookie
"""
import base64, hashlib, json, os, struct, sys, urllib.error, urllib.request
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec

def b64(b): return base64.urlsafe_b64encode(b).rstrip(b"=").decode()
def unb64(s): return base64.urlsafe_b64decode(s + "=" * (-len(s) % 4))

def head(major, n):
    if n < 24: return bytes([(major << 5) | n])
    if n < 256: return bytes([(major << 5) | 24, n])
    return bytes([(major << 5) | 25]) + struct.pack(">H", n)
def cint(i): return head(0, i) if i >= 0 else head(1, -1 - i)
def cbytes(b): return head(2, len(b)) + b
def ctext(s): return head(3, len(s)) + s.encode()

def post(base, origin, path, body):
    req = urllib.request.Request(base + path, data=json.dumps(body).encode(), method="POST",
        headers={"content-type": "application/json", "origin": origin})
    try:
        with urllib.request.urlopen(req) as r:
            return json.load(r), r.headers
    except urllib.error.HTTPError as e:
        sys.exit(f"{path}: {e.code} {e.read().decode()}")

def client_data(kind, challenge, origin):
    return json.dumps({"type": kind, "challenge": challenge, "origin": origin}).encode()

def rp_hash(origin):
    host = origin.split("://", 1)[1].split("/")[0].split(":")[0]
    return hashlib.sha256(host.encode()).digest()

state_file, cmd = sys.argv[1], sys.argv[2]
if cmd == "register":
    base, origin, token, name = sys.argv[3:7]
    key = ec.generate_private_key(ec.SECP256R1())
    cred_id = os.urandom(16)
    o, _ = post(base, origin, "/setup/options", {"token": token, "name": name})
    nums = key.public_key().public_numbers()
    cose = (head(5, 5) + cint(1) + cint(2) + cint(3) + cint(-7) + cint(-1) + cint(1)
            + cint(-2) + cbytes(nums.x.to_bytes(32, "big")) + cint(-3) + cbytes(nums.y.to_bytes(32, "big")))
    ad = rp_hash(origin) + bytes([0x45]) + struct.pack(">I", 0) + bytes(16) \
        + struct.pack(">H", len(cred_id)) + cred_id + cose
    att = head(5, 3) + ctext("fmt") + ctext("none") + ctext("attStmt") + head(5, 0) \
        + ctext("authData") + cbytes(ad)
    cd = client_data("webauthn.create", o["publicKey"]["challenge"], origin)
    r, _ = post(base, origin, "/setup/verify", {"token": token, "name": name,
        "ceremony": o["ceremony"], "credential": {"id": b64(cred_id), "rawId": b64(cred_id),
        "type": "public-key", "response": {"clientDataJSON": b64(cd), "attestationObject": b64(att)}}})
    pem = key.private_bytes(serialization.Encoding.PEM, serialization.PrivateFormat.PKCS8,
                            serialization.NoEncryption()).decode()
    json.dump({"key": pem, "id": b64(cred_id), "count": 0}, open(state_file, "w"))
    print("registered" if r.get("ok") else r)
elif cmd == "login":
    base, origin = sys.argv[3:5]
    st = json.load(open(state_file))
    key = serialization.load_pem_private_key(st["key"].encode(), None)
    o, _ = post(base, origin, "/login/options", {})
    st["count"] += 1
    ad = rp_hash(origin) + bytes([0x05]) + struct.pack(">I", st["count"])
    cd = client_data("webauthn.get", o["publicKey"]["challenge"], origin)
    sig = key.sign(ad + hashlib.sha256(cd).digest(), ec.ECDSA(hashes.SHA256()))
    _, headers = post(base, origin, "/login/verify", {"ceremony": o["ceremony"], "credential": {
        "id": st["id"], "rawId": st["id"], "type": "public-key", "response": {
        "clientDataJSON": b64(cd), "authenticatorData": b64(ad), "signature": b64(sig)}}})
    json.dump(st, open(state_file, "w"))
    print(headers["set-cookie"].split(";")[0])
