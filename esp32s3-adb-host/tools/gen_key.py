#!/usr/bin/env python3
"""Generate a dedicated ADB host key pair for the ESP32-S3 firmware.

`adb keygen` produces the key in exactly the format adbd expects (PKCS#8 PEM
private key + the special adb public-key blob). We convert the PEM to DER
because the firmware embeds it with include_bytes! and parses it with
rsa::RsaPrivateKey::from_pkcs8_der.

Usage: python tools/gen_key.py
"""

import base64
import os
import pathlib
import shutil
import subprocess
import sys

HERE = pathlib.Path(__file__).resolve().parent
KEYS = HERE.parent / "keys"
KEYS.mkdir(exist_ok=True)

adb = shutil.which("adb")
if adb is None:
    candidate = pathlib.Path(os.environ.get("LOCALAPPDATA", "")) / "Android/Sdk/platform-tools/adb.exe"
    if candidate.exists():
        adb = str(candidate)
if adb is None:
    sys.exit("adb not found: add Android SDK platform-tools to PATH")

private = KEYS / "adbkey"
print("generating", private)
subprocess.run([adb, "keygen", str(private)], check=True)

pem = private.read_text(encoding="ascii")
b64 = "".join(line.strip() for line in pem.splitlines() if not line.startswith("-----"))
der = base64.b64decode(b64)
(KEYS / "adbkey.der").write_bytes(der)

# adbkey.pub is one line: "<base64 android_pubkey blob> <comment>".
# Re-derive it from the private key we just generated instead of trusting the
# file on disk: the firmware signs with adbkey.der and sends adbkey.pub, so if
# the two ever get out of sync the phone stores a public key that can never
# verify our SIGNATURE -> "allow USB debugging?" on every replug.
derived = subprocess.run(
    [adb, "pubkey", str(private)], check=True, capture_output=True, text=True
).stdout.strip()
b64 = derived.split(" ", 1)[0]
blob = base64.b64decode(b64)
assert len(blob) == 524, "android_pubkey blob must be 524 bytes"
assert int.from_bytes(blob[:4], "little") == 64, "2048-bit key: len_words must be 64"
assert int.from_bytes(blob[520:524], "little") == 65537, "e must be 65537"
pub = b64 + " esp32s3-adb-host"
(KEYS / "adbkey.pub").write_text(pub, encoding="ascii")

print("adbkey.der =", len(der), "bytes, adbkey.pub =", len(pub), "bytes")
print("NOTE: keys changed -> revoke USB debugging authorizations on the phone once.")
print("WARNING: adbkey / adbkey.der are PRIVATE keys. Do not commit them.")
