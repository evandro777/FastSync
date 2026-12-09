#!/usr/bin/env bash
# One-off: make the key that signs the Android APK.
#   android/new-keystore.sh [folder-for-the-key]
# Writes the key and the two values for the GitHub secrets ANDROID_KEYSTORE_B64 and ANDROID_KEYSTORE_PASSWORD to a
# folder outside the repository. LOSE THE KEY AND NO INSTALLED COPY CAN BE UPDATED: back the folder up somewhere private.
set -euo pipefail
umask 077
dir=${1:-$HOME/.local/share/fastsync-android-signing}
jks=$dir/fastsync-release.jks

[ ! -e "$jks" ] || { echo "$jks already exists: refusing to make a new key" >&2; exit 1; }
# The key must never end up in the repository or in a synced folder.
case "$(realpath -m "$dir")" in
  "$(realpath "$(dirname "$0")/..")"/* | */Dropbox/*) echo "put the key outside the repository and Dropbox, e.g. ~/.local/share/" >&2; exit 1 ;;
esac
mkdir -p "$dir"

# One password for the file and the key (a PKCS12 file has just one), passed in the environment, not the arguments.
export FASTSYNC_NEW_PASSWORD
FASTSYNC_NEW_PASSWORD=$(openssl rand -base64 24 | tr -d '/+=')
keytool -genkeypair -keystore "$jks" -storetype PKCS12 -alias fastsync -keyalg RSA -keysize 4096 -validity 36500 \
  -dname "CN=FastSync" -storepass:env FASTSYNC_NEW_PASSWORD -keypass:env FASTSYNC_NEW_PASSWORD
base64 -w0 "$jks" > "$dir/ANDROID_KEYSTORE_B64.txt"
printf %s "$FASTSYNC_NEW_PASSWORD" > "$dir/ANDROID_KEYSTORE_PASSWORD.txt"

cat <<EOF

Key made in $dir:
  fastsync-release.jks            the key (back it up)
  ANDROID_KEYSTORE_B64.txt        value of the secret ANDROID_KEYSTORE_B64
  ANDROID_KEYSTORE_PASSWORD.txt   value of the secret ANDROID_KEYSTORE_PASSWORD
Add both secrets in the repository: Settings -> Secrets and variables -> Actions. See RELEASING.md.
EOF
