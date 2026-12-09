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
# Keep it verbatim (minus trailing newline); the firmware sends it as-is.
pub = (KEYS / "adbkey.pub").read_text(encoding="ascii").strip()
(KEYS / "adbkey.pub").write_text(pub, encoding="ascii")

print("adbkey.der =", len(der), "bytes, adbkey.pub =", len(pub), "bytes")
print("WARNING: adbkey / adbkey.der are PRIVATE keys. Do not commit them.")
