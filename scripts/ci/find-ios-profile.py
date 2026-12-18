#!/usr/bin/env python3
"""Find the newest Paseo RS provisioning profile that covers every requested device."""

import argparse
import datetime as dt
import glob
import hashlib
import json
import os
import plistlib
import subprocess
import sys


def decode(path):
    result = subprocess.run(
        ["security", "cms", "-D", "-i", path], capture_output=True, check=False
    )
    if result.returncode:
        return None
    try:
        return plistlib.loads(result.stdout)
    except (plistlib.InvalidFileException, ValueError):
        return None


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--udid", action="append", required=True)
    parser.add_argument("--team-id", default="82HNL64J77")
    parser.add_argument("--bundle-id", default="sh.paseo.rs")
    parser.add_argument("--preferred-uuid", default="")
    parser.add_argument("--signing-identity")
    parser.add_argument(
        "--profile-dir",
        action="append",
        default=[],
        help="Profile directory; defaults to the Xcode user and system locations.",
    )
    args = parser.parse_args()

    directories = args.profile_dir or [
        os.path.expanduser("~/Library/Developer/Xcode/UserData/Provisioning Profiles"),
        "/Library/MobileDevice/Provisioning Profiles",
    ]
    candidates = []
    for directory in directories:
        for path in glob.glob(os.path.join(directory, "*.mobileprovision")):
            profile = decode(path)
            if not profile:
                continue
            entitlements = profile.get("Entitlements", {})
            app_id = entitlements.get("application-identifier", "")
            prefixes = profile.get("ApplicationIdentifierPrefix", [])
            teams = profile.get("TeamIdentifier", [])
            if args.team_id not in teams or args.team_id not in prefixes:
                continue
            if not (app_id == f"{args.team_id}.{args.bundle_id}" or app_id == f"{args.team_id}.*"):
                continue
            if args.signing_identity:
                if app_id != f"{args.team_id}.{args.bundle_id}":
                    continue
                if not any(
                    hashlib.sha1(cert).hexdigest() == args.signing_identity.lower()
                    for cert in profile.get("DeveloperCertificates", [])
                ):
                    continue
            devices = set(profile.get("ProvisionedDevices", []))
            if not set(args.udid).issubset(devices):
                continue
            expiry = profile.get("ExpirationDate")
            if not isinstance(expiry, dt.datetime):
                continue
            if expiry.tzinfo is None:
                expiry = expiry.replace(tzinfo=dt.timezone.utc)
            candidates.append(
                {
                    "uuid": profile.get("UUID", ""),
                    "expirationEpoch": int(expiry.timestamp()),
                    "expirationDate": expiry.isoformat(),
                    "path": path,
                }
            )

    if not candidates:
        return 1
    # An expired preferred profile must not hide its replacement after a LAN import.
    best = max(candidates, key=lambda item: (item["expirationEpoch"], item["uuid"] == args.preferred_uuid))
    print(json.dumps(best, separators=(",", ":")))
    return 0


if __name__ == "__main__":
    sys.exit(main())
