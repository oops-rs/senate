#!/bin/sh
# Install prebuilt `senate` and `senated` binaries from GitHub Releases.
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/oops-rs/senate/main/install.sh | sh
#   curl -fsSL https://raw.githubusercontent.com/oops-rs/senate/main/install.sh | sh -s -- --version v0.15.0
#
# Environment variables:
#   SENATE_VERSION      Release tag to install (default: latest release)
#   SENATE_INSTALL_DIR  Destination directory (default: /usr/local/bin on Linux when writable, else $HOME/.local/bin)
#   SENATE_REPO         GitHub repository (default: oops-rs/senate)

set -eu

REPO="${SENATE_REPO:-oops-rs/senate}"
VERSION="${SENATE_VERSION:-}"
INSTALL_DIR="${SENATE_INSTALL_DIR:-}"
DRY_RUN=0

say() {
    printf 'senate-install: %s\n' "$*"
}

warn() {
    printf 'senate-install: warning: %s\n' "$*" >&2
}

die() {
    printf 'senate-install: error: %s\n' "$*" >&2
    exit 1
}

usage() {
    cat <<'EOF'
Install prebuilt `senate` and `senated` binaries from GitHub Releases.

Usage:
  install.sh [options]

Options:
  -v, --version <tag>   Release tag or version to install (e.g. v0.15.0 or 0.15.0)
  -d, --dir <path>      Install directory (default: /usr/local/bin on Linux when writable, else ~/.local/bin)
  --dry-run             Print resolved target, version, URLs, and exit
  -h, --help            Show this help message

Environment:
  SENATE_VERSION        Same as --version
  SENATE_INSTALL_DIR    Same as --dir
  SENATE_REPO           Override GitHub repo (default: oops-rs/senate)
EOF
}

while [ $# -gt 0 ]; do
    case "$1" in
        -v|--version)
            [ $# -ge 2 ] || die "$1 requires an argument"
            VERSION="$2"
            shift 2
            ;;
        -d|--dir)
            [ $# -ge 2 ] || die "$1 requires an argument"
            INSTALL_DIR="$2"
            shift 2
            ;;
        --dry-run)
            DRY_RUN=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            die "unknown argument: $1 (run with --help for usage)"
            ;;
    esac
done

detect_target() {
    os="$(uname -s 2>/dev/null || echo unknown)"
    arch="$(uname -m 2>/dev/null || echo unknown)"

    case "$os" in
        Darwin)
            # Under Rosetta, uname -m reports x86_64 on Apple silicon.
            if [ "$arch" = "x86_64" ] && [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || echo 0)" = "1" ]; then
                arch="arm64"
            fi
            case "$arch" in
                arm64|aarch64) echo "aarch64-apple-darwin" ;;
                x86_64|amd64)  die "Intel macOS (x86_64) prebuilt binaries are not published; install via Cargo: cargo install senate senated" ;;
                *) die "unsupported macOS architecture: $arch" ;;
            esac
            ;;
        Linux)
            case "$arch" in
                x86_64|amd64)  echo "x86_64-unknown-linux-gnu" ;;
                aarch64|arm64) echo "aarch64-unknown-linux-gnu" ;;
                *) die "unsupported Linux architecture: $arch" ;;
            esac
            ;;
        MINGW*|MSYS*|CYGWIN*)
            die "detected Windows shell ($os). Run PowerShell instead: irm https://raw.githubusercontent.com/${REPO}/main/install.ps1 | iex"
            ;;
        *)
            die "unsupported operating system: $os"
            ;;
    esac
}

have_cmd() {
    command -v "$1" >/dev/null 2>&1
}

download() {
    url="$1"
    dest="$2"
    if have_cmd curl; then
        curl -fsSL --retry 3 --retry-delay 1 "$url" -o "$dest"
    elif have_cmd wget; then
        wget -qO "$dest" "$url"
    else
        die "curl or wget is required to download release archives"
    fi
}

resolve_latest_tag() {
    latest_url="https://github.com/${REPO}/releases/latest"
    tag=""
    if have_cmd curl; then
        effective="$(curl -fsSLI -o /dev/null -w '%{url_effective}' "$latest_url" 2>/dev/null || true)"
        case "$effective" in
            */releases/tag/*)
                tag="${effective##*/releases/tag/}"
                ;;
        esac
    fi
    if [ -z "$tag" ] && have_cmd curl; then
        tag="$(curl -fsSL "https://api.github.com/repos/${REPO}/releases/latest" 2>/dev/null \
            | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' \
            | head -n 1 || true)"
    elif [ -z "$tag" ] && have_cmd wget; then
        tag="$(wget -qO- "https://api.github.com/repos/${REPO}/releases/latest" 2>/dev/null \
            | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' \
            | head -n 1 || true)"
    fi
    [ -n "$tag" ] || die "could not resolve the latest release tag from https://github.com/${REPO}/releases (pass --version vX.Y.Z explicitly)"
    printf '%s\n' "$tag"
}

verify_sha256() {
    archive_file="$1"
    sums_file="$2"
    archive_name="$(basename "$archive_file")"
    expected="$(awk -v name="$archive_name" '$2 == name || $2 == "*" name { print $1; exit }' "$sums_file")"
    [ -n "$expected" ] || die "checksum entry for ${archive_name} not found in SHA256SUMS.txt"

    if have_cmd sha256sum; then
        actual="$(sha256sum "$archive_file" | awk '{ print $1 }')"
    elif have_cmd shasum; then
        actual="$(shasum -a 256 "$archive_file" | awk '{ print $1 }')"
    elif have_cmd openssl; then
        actual="$(openssl dgst -sha256 "$archive_file" | awk '{ print $NF }')"
    else
        die "sha256sum, shasum, or openssl is required to verify download integrity"
    fi

    if [ "$actual" != "$expected" ]; then
        die "SHA-256 mismatch for ${archive_name}: expected ${expected}, got ${actual}"
    fi
    say "verified SHA-256 (${actual})"
}

default_install_dir() {
    os="$(uname -s 2>/dev/null || echo unknown)"
    if [ "$os" = "Linux" ]; then
        if [ "$(id -u 2>/dev/null || echo 1)" -eq 0 ] || { [ -d /usr/local/bin ] && [ -w /usr/local/bin ]; }; then
            case ":${PATH:-}:" in
                *":/usr/local/bin:"*)
                    echo "/usr/local/bin"
                    return
                    ;;
            esac
        fi
    fi
    echo "${HOME}/.local/bin"
}

if [ -z "$INSTALL_DIR" ]; then
    INSTALL_DIR="$(default_install_dir)"
fi

TARGET="$(detect_target)"

if [ -z "$VERSION" ]; then
    VERSION="$(resolve_latest_tag)"
else
    case "$VERSION" in
        v*) ;;
        *) VERSION="v${VERSION}" ;;
    esac
fi

ARCHIVE_NAME="senate-${VERSION}-${TARGET}.tar.gz"
BASE_URL="${SENATE_DOWNLOAD_BASE_URL:-https://github.com/${REPO}/releases/download/${VERSION}}"
ARCHIVE_URL="${BASE_URL}/${ARCHIVE_NAME}"
SUMS_URL="${BASE_URL}/SHA256SUMS.txt"

if [ "$DRY_RUN" -eq 1 ]; then
    say "dry run:"
    printf '  repo:        %s\n' "$REPO"
    printf '  version:     %s\n' "$VERSION"
    printf '  target:      %s\n' "$TARGET"
    printf '  archive:     %s\n' "$ARCHIVE_URL"
    printf '  checksums:   %s\n' "$SUMS_URL"
    printf '  install dir: %s\n' "$INSTALL_DIR"
    exit 0
fi

have_cmd tar || die "tar is required to unpack ${ARCHIVE_NAME}"

TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/senate-install.XXXXXX")"
trap 'rm -rf "$TMP_DIR"' EXIT INT TERM

say "downloading ${ARCHIVE_NAME} (${VERSION})..."
download "$ARCHIVE_URL" "${TMP_DIR}/${ARCHIVE_NAME}" \
    || die "failed to download ${ARCHIVE_URL} (check that release ${VERSION} has prebuilt binaries for ${TARGET})"
download "$SUMS_URL" "${TMP_DIR}/SHA256SUMS.txt" \
    || die "failed to download ${SUMS_URL}"

verify_sha256 "${TMP_DIR}/${ARCHIVE_NAME}" "${TMP_DIR}/SHA256SUMS.txt"

tar -xzf "${TMP_DIR}/${ARCHIVE_NAME}" -C "$TMP_DIR"
UNPACKED="${TMP_DIR}/senate-${VERSION}-${TARGET}"
[ -f "${UNPACKED}/senate" ] && [ -f "${UNPACKED}/senated" ] \
    || die "archive ${ARCHIVE_NAME} did not contain expected senate and senated binaries"

mkdir -p "$INSTALL_DIR"

# Install atomically via sibling temp files so running binaries (especially on
# macOS) are never overwritten in place.
for bin in senate senated; do
    tmp_bin="${INSTALL_DIR}/.${bin}.new.$$"
    cp "${UNPACKED}/${bin}" "$tmp_bin"
    chmod 755 "$tmp_bin"
    mv -f "$tmp_bin" "${INSTALL_DIR}/${bin}"
done

say "installed into ${INSTALL_DIR}:"
printf '  %s\n' "$("${INSTALL_DIR}/senate" --version)"
printf '  %s\n' "$("${INSTALL_DIR}/senated" --version)"

case ":${PATH:-}:" in
    *":${INSTALL_DIR}:"*)
        existing="$(command -v senate 2>/dev/null || true)"
        if [ -n "$existing" ] && [ "$existing" != "${INSTALL_DIR}/senate" ]; then
            warn "another 'senate' appears earlier on PATH: ${existing}"
            warn "put ${INSTALL_DIR} ahead of $(dirname "$existing") on PATH or remove the older copy"
        fi
        ;;
    *)
        warn "${INSTALL_DIR} is not on your PATH."
        printf '  Add it to your shell profile:\n'
        printf '    export PATH="%s:$PATH"\n' "$INSTALL_DIR"
        ;;
esac

printf '\nNext steps:\n'
printf '  First time:  senate setup\n'
printf '  Upgrading:   senate setup service install --yes && senate setup doctor\n'
