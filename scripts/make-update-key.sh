#!/usr/bin/env bash
# Makes the key pair that signs Ferrite's updates. Run it once, from the
# repository, in Git Bash (Windows) or any shell with openssl 3 and gh:
#
#     bash scripts/make-update-key.sh
#
# It writes the private key to a file in your home folder, stores it as the
# repository secret UPDATE_SIGNING_KEY, and writes the public key to
# crates/api/src/update.pub, which is compiled into the programs. The private
# key is never printed. Afterwards: keep the file somewhere safe (a password
# manager), delete it from the disk, and commit update.pub.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
key="${KEY_FILE:-$HOME/ferrite-update-key.pem}"
pub="${PUB_FILE:-$root/crates/api/src/update.pub}"

command -v openssl > /dev/null || { echo "openssl was not found. On Windows, run this in Git Bash." >&2; exit 1; }
if [ -z "${SKIP_SECRET:-}" ]; then
  command -v gh > /dev/null || { echo "gh (the GitHub CLI) was not found." >&2; exit 1; }
  gh auth status > /dev/null 2>&1 || { echo "gh is not signed in: run 'gh auth login' first." >&2; exit 1; }
fi

# A second key would lock every installed copy out of its updates.
if [ -s "$pub" ]; then
  echo "$pub already holds a key. Installed copies trust that one; nothing was changed." >&2
  exit 1
fi
if [ -e "$key" ]; then
  echo "$key already exists; nothing was changed. Move it away if you really want a new key." >&2
  exit 1
fi

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

(umask 077 && openssl genpkey -algorithm ed25519 -out "$key")
openssl pkey -in "$key" -pubout -out "$work/public.pem"

# Sign and verify something, the way a release does, before anything depends on the key.
printf 'ferrite' > "$work/message"
openssl pkeyutl -sign -rawin -inkey "$key" -in "$work/message" -out "$work/signature"
openssl pkeyutl -verify -pubin -inkey "$work/public.pem" -rawin -in "$work/message" -sigfile "$work/signature" > /dev/null

if [ -z "${SKIP_SECRET:-}" ]; then
  (cd "$root" && gh secret set UPDATE_SIGNING_KEY < "$key")
fi
cp "$work/public.pem" "$pub"

echo
echo "Done."
echo "  Private key: $key"
[ -n "${SKIP_SECRET:-}" ] || echo "  Secret:      UPDATE_SIGNING_KEY is set on the repository"
echo "  Public key:  $pub"
echo
cat "$pub"
echo
echo "Now:"
echo "  1. Store $key in your password manager."
echo "  2. Delete it from the disk."
echo "  3. Commit crates/api/src/update.pub."
