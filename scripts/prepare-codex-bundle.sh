#!/bin/bash
#
# Downloads portable Node.js, installs @openai/codex, then extracts only the
# native binary + rg into src-tauri/codex-runtime/.  The JS wrapper / Node
# runtime are NOT shipped — Alfred invokes the native codex binary directly.
#
# Usage:
#   bash scripts/prepare-codex-bundle.sh
#
set -euo pipefail

NODE_VERSION="${NODE_VERSION:-v22.15.0}"
# The codex Alfred ships. Keep it equal to prepare-codex-bundle.ps1, and run
# scripts/codex-tools-check.mjs on the new version before changing it.
CODEX_VERSION="0.180.0"

# Detect architecture
ARCH=$(uname -m)
if [ "$ARCH" = "arm64" ] || [ "$ARCH" = "aarch64" ]; then
    NODE_ARCH="arm64"
    CODEX_PKG="@openai/codex-darwin-arm64"
    VENDOR_TRIPLE="aarch64-apple-darwin"
else
    NODE_ARCH="x64"
    CODEX_PKG="@openai/codex-darwin-x64"
    VENDOR_TRIPLE="x86_64-apple-darwin"
fi

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
TAURI_DIR="$SCRIPT_DIR/../src-tauri"
OUT_DIR="$TAURI_DIR/codex-runtime"
STAGE_DIR="$(mktemp -d)"
NODE_DIR_NAME="node-${NODE_VERSION}-darwin-${NODE_ARCH}"
NODE_URL="https://nodejs.org/dist/${NODE_VERSION}/${NODE_DIR_NAME}.tar.gz"
TAR_PATH="/tmp/${NODE_DIR_NAME}.tar.gz"

echo "=== Prepare Codex Bundle (macOS ${NODE_ARCH}) ==="
echo "Node version : ${NODE_VERSION} (${NODE_ARCH})"
echo "Output dir   : ${OUT_DIR}"

# Clean previous bundle
rm -rf "$OUT_DIR"
mkdir -p "$OUT_DIR"

# ── 1. Download Node.js portable (needed to run npm) ─────────────
if [ ! -f "$TAR_PATH" ]; then
    echo "Downloading Node.js from $NODE_URL ..."
    curl -fsSL "$NODE_URL" -o "$TAR_PATH"
else
    echo "Using cached Node.js tarball at $TAR_PATH"
fi

# ── 2. Extract Node.js to staging dir ────────────────────────────
echo "Extracting Node.js to staging dir..."
tar xzf "$TAR_PATH" -C "$STAGE_DIR" --strip-components=1

NODE_BIN="$STAGE_DIR/bin/node"
if [ ! -f "$NODE_BIN" ]; then
    echo "ERROR: node not found at $NODE_BIN after extraction"
    exit 1
fi

# ── 3. Install @openai/codex via npm (in staging dir) ────────────
NPM_CMD="$STAGE_DIR/bin/npm"
echo "Installing @openai/codex@${CODEX_VERSION} via portable npm..."
"$NPM_CMD" install -g "@openai/codex@${CODEX_VERSION}" --prefix="$STAGE_DIR" 2>&1

# ── 4. Locate native binary and copy to output ──────────────────
# 2026-05-24 : @openai/codex@0.133+ ships the native binaries via npm-alias
# optional dependencies (e.g. @openai/codex-darwin-arm64) at the FLAT path
# `node_modules/@openai/codex-darwin-arm64/...`, not nested under codex/.
# Layout inside vendor/{triple}/ also changed : `codex/codex` → `bin/codex`
# and `path/rg` → `codex-path/rg`.
# Try flat layout first, fall back to legacy nested for older pinned versions.
VENDOR_DIR=""
for candidate in \
    "$STAGE_DIR/lib/node_modules/${CODEX_PKG}/vendor/${VENDOR_TRIPLE}" \
    "$STAGE_DIR/node_modules/${CODEX_PKG}/vendor/${VENDOR_TRIPLE}" \
    "$STAGE_DIR/lib/node_modules/@openai/codex/node_modules/${CODEX_PKG}/vendor/${VENDOR_TRIPLE}" \
    "$STAGE_DIR/node_modules/@openai/codex/node_modules/${CODEX_PKG}/vendor/${VENDOR_TRIPLE}"
do
    if [ -d "$candidate" ]; then
        VENDOR_DIR="$candidate"
        break
    fi
done

if [ -z "$VENDOR_DIR" ]; then
    echo "ERROR: vendor dir not found for ${CODEX_PKG} / ${VENDOR_TRIPLE}"
    echo "Staging tree under @openai:"
    find "$STAGE_DIR" -type d -name "codex*" 2>/dev/null || true
    rm -rf "$STAGE_DIR"
    exit 1
fi

# New layout (0.133+): bin/codex ; fallback to legacy codex/codex
NATIVE_BIN="$VENDOR_DIR/bin/codex"
if [ ! -f "$NATIVE_BIN" ]; then
    NATIVE_BIN="$VENDOR_DIR/codex/codex"
fi
if [ ! -f "$NATIVE_BIN" ]; then
    echo "ERROR: Native codex binary not found in $VENDOR_DIR (tried bin/codex + codex/codex)"
    find "$VENDOR_DIR" -type f 2>/dev/null || true
    rm -rf "$STAGE_DIR"
    exit 1
fi

# Copy native binary
cp "$NATIVE_BIN" "$OUT_DIR/codex"
chmod +x "$OUT_DIR/codex"
echo "codex binary OK ($NATIVE_BIN)"

# codex >= 0.17x runs every tool call (incl. MCP) through a sibling
# `codex-code-mode-host`, resolved next to the codex binary. Without it every
# alfred-mcp tool call fails and analyses produce nothing (v0.4.16
# regression). Fail the build rather than ship it.
HOST_BIN="$(dirname "$NATIVE_BIN")/codex-code-mode-host"
if [ -f "$HOST_BIN" ]; then
    cp "$HOST_BIN" "$OUT_DIR/codex-code-mode-host"
    chmod +x "$OUT_DIR/codex-code-mode-host"
    echo "codex-code-mode-host OK ($HOST_BIN)"
elif [ "$(basename "$(dirname "$NATIVE_BIN")")" = "bin" ]; then
    echo "ERROR: codex-code-mode-host missing next to $NATIVE_BIN (required by codex >= 0.17x)"
    rm -rf "$STAGE_DIR"
    exit 1
fi

# Copy rg — new layout `codex-path/rg`, legacy `path/rg`
RG_BIN="$VENDOR_DIR/codex-path/rg"
if [ ! -f "$RG_BIN" ]; then
    RG_BIN="$VENDOR_DIR/path/rg"
fi
if [ -f "$RG_BIN" ]; then
    mkdir -p "$OUT_DIR/path"
    cp "$RG_BIN" "$OUT_DIR/path/rg"
    chmod +x "$OUT_DIR/path/rg"
    echo "rg binary OK ($RG_BIN)"
else
    echo "WARNING: rg not found in $VENDOR_DIR (tried codex-path/rg + path/rg)"
fi

# Verify version
INSTALLED="$("$OUT_DIR/codex" --version 2>&1)" || true
if [ "$INSTALLED" != "codex-cli ${CODEX_VERSION}" ]; then
    echo "ERROR: bundled codex is '$INSTALLED', expected 'codex-cli ${CODEX_VERSION}'"
    rm -rf "$STAGE_DIR"
    exit 1
fi
echo "codex version: $INSTALLED"

# ── 5. Clean up staging dir ──────────────────────────────────────
rm -rf "$STAGE_DIR"

SIZE=$(du -sh "$OUT_DIR" | cut -f1)
echo "Bundle size: $SIZE"
echo "=== Done. Run 'npm run build:macos' to create the DMG. ==="
