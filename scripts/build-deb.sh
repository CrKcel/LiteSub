#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

TARGET=""
SKIP_BUILD=0
OUTPUT_DIR="$ROOT_DIR/target/debian"

usage() {
    cat <<'EOF'
Usage: scripts/build-deb.sh [OPTIONS]

Build a Debian (.deb) package for LiteSub.

Options:
  --target <TRIPLE>    Rust target triple (e.g. x86_64-unknown-linux-gnu)
  --skip-build         Skip running cargo build --release
  --output-dir <DIR>   Output directory for .deb file (default: target/debian)
  -h, --help           Show this help
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --target)
            TARGET="${2:?missing value for --target}"
            shift 2
            ;;
        --skip-build)
            SKIP_BUILD=1
            shift
            ;;
        --output-dir)
            OUTPUT_DIR="${2:?missing value for --output-dir}"
            shift 2
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "Unknown option: $1" >&2
            usage >&2
            exit 1
            ;;
    esac
done

# Extract package metadata from Cargo.toml [package] section
PKG_NAME="$(awk -F'"' '/^\[package\]/{in_pkg=1;next} /^\[/{in_pkg=0} in_pkg && /^name[[:space:]]*=/{print $2; exit}' Cargo.toml)"
PKG_VERSION="$(awk -F'"' '/^\[package\]/{in_pkg=1;next} /^\[/{in_pkg=0} in_pkg && /^version[[:space:]]*=/{print $2; exit}' Cargo.toml)"
PKG_DESC="$(awk -F'"' '/^\[package\]/{in_pkg=1;next} /^\[/{in_pkg=0} in_pkg && /^description[[:space:]]*=/{print $2; exit}' Cargo.toml)"

if [[ -z "$PKG_NAME" || -z "$PKG_VERSION" ]]; then
    echo "Failed to parse package name/version from Cargo.toml" >&2
    exit 1
fi

# Determine Rust binary path and Debian architecture
if [[ -n "$TARGET" ]]; then
    BIN_PATH="$ROOT_DIR/target/$TARGET/release/$PKG_NAME"
    ARCH_RAW="${TARGET%%-*}"
else
    BIN_PATH="$ROOT_DIR/target/release/$PKG_NAME"
    ARCH_RAW="$(uname -m)"
fi

case "$ARCH_RAW" in
    x86_64|amd64)   DEB_ARCH="amd64" ;;
    aarch64|arm64)  DEB_ARCH="arm64" ;;
    armv7*)         DEB_ARCH="armhf" ;;
    i686|i386)      DEB_ARCH="i386" ;;
    riscv64*)       DEB_ARCH="riscv64" ;;
    *)
        echo "Unsupported architecture: $ARCH_RAW" >&2
        exit 1
        ;;
esac

# Build release binary
if [[ "$SKIP_BUILD" -eq 0 ]]; then
    echo "==> Building release binary..."
    if [[ -n "$TARGET" ]]; then
        cargo build --release --target "$TARGET"
    else
        cargo build --release
    fi
fi

if [[ ! -f "$BIN_PATH" ]]; then
    echo "Release binary not found: $BIN_PATH" >&2
    exit 1
fi

# Prepare staging directory
WORK_DIR="$(mktemp -d)"
trap 'rm -rf "$WORK_DIR"' EXIT

PKG_ROOT="$WORK_DIR/pkg"
DATA_DIR="$PKG_ROOT"
CONTROL_DIR="$PKG_ROOT/DEBIAN"

mkdir -p \
    "$CONTROL_DIR" \
    "$DATA_DIR/usr/bin" \
    "$DATA_DIR/lib/systemd/system" \
    "$DATA_DIR/etc/litesub" \
    "$DATA_DIR/usr/share/doc/$PKG_NAME"

# Install binary (and strip if native strip works)
install -m 0755 "$BIN_PATH" "$DATA_DIR/usr/bin/$PKG_NAME"
if command -v strip >/dev/null 2>&1; then
    strip --strip-unneeded "$DATA_DIR/usr/bin/$PKG_NAME" 2>/dev/null || true
fi

# Install systemd unit, default config files, and docs
install -m 0644 "$ROOT_DIR/packaging/deb/litesub.service" "$DATA_DIR/lib/systemd/system/litesub.service"
install -m 0600 "$ROOT_DIR/config/config.example.toml" "$DATA_DIR/etc/litesub/config.toml"
install -m 0644 "$ROOT_DIR/config/mihomo.example.yaml" "$DATA_DIR/etc/litesub/mihomo.yaml"
install -m 0644 "$ROOT_DIR/README.md" "$DATA_DIR/usr/share/doc/$PKG_NAME/README.md"
install -m 0644 "$ROOT_DIR/packaging/deb/copyright" "$DATA_DIR/usr/share/doc/$PKG_NAME/copyright"

# Compute Installed-Size (in KiB)
INSTALLED_SIZE="$(du -sk --exclude=DEBIAN "$DATA_DIR" | awk '{print $1}')"

# Write DEBIAN/control
cat > "$CONTROL_DIR/control" <<EOF
Package: $PKG_NAME
Version: $PKG_VERSION
Section: net
Priority: optional
Architecture: $DEB_ARCH
Depends: libc6 (>= 2.34), libgcc-s1 (>= 4.2)
Installed-Size: $INSTALLED_SIZE
Maintainer: CrKcel <140730205+CrKcel@users.noreply.github.com>
Description: $PKG_DESC
 LiteSub polls Xray StatsService incrementally over gRPC, persists monthly
 traffic usage atomically, supports unidirectional and bidirectional billing,
 and dynamically injects traffic info into Mihomo subscription templates.
EOF
chmod 0644 "$CONTROL_DIR/control"

# Write DEBIAN/conffiles
cat > "$CONTROL_DIR/conffiles" <<'EOF'
/etc/litesub/config.toml
/etc/litesub/mihomo.yaml
EOF
chmod 0644 "$CONTROL_DIR/conffiles"

# Copy maintainer scripts
for script in postinst prerm postrm; do
    install -m 0755 "$ROOT_DIR/packaging/deb/$script" "$CONTROL_DIR/$script"
done

# Generate DEBIAN/md5sums (excluding conffiles under etc/)
(
    cd "$DATA_DIR"
    find usr lib -type f | sort | xargs md5sum > "$CONTROL_DIR/md5sums"
)
chmod 0644 "$CONTROL_DIR/md5sums"

mkdir -p "$OUTPUT_DIR"
DEB_FILE="$OUTPUT_DIR/${PKG_NAME}_${PKG_VERSION}_${DEB_ARCH}.deb"
rm -f "$DEB_FILE"

echo "==> Packaging $DEB_FILE ..."
if command -v dpkg-deb >/dev/null 2>&1; then
    dpkg-deb --root-owner-group --build "$PKG_ROOT" "$DEB_FILE"
else
    # Pure tar + xz + ar assembly (100% standard Debian 2.0 archive format)
    AR_DIR="$WORK_DIR/ar"
    mkdir -p "$AR_DIR"

    printf '2.0\n' > "$AR_DIR/debian-binary"

    (
        cd "$CONTROL_DIR"
        tar --format=gnu --numeric-owner --owner=0 --group=0 -cf - . | xz -9 > "$AR_DIR/control.tar.xz"
    )

    (
        cd "$DATA_DIR"
        tar --format=gnu --numeric-owner --owner=0 --group=0 --exclude='./DEBIAN' -cf - . | xz -9 > "$AR_DIR/data.tar.xz"
    )

    (
        cd "$AR_DIR"
        ar rc "$DEB_FILE" debian-binary control.tar.xz data.tar.xz
    )
fi

echo "==> Built: $DEB_FILE ($(du -h "$DEB_FILE" | awk '{print $1}'))"
