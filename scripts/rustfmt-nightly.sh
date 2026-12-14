#!/usr/bin/env bash
# Wrapper for dprint exec: nightly rustfmt (for the unstable options in rustfmt.toml) when rustup
# has it, otherwise whatever rustfmt is on PATH.
if rustup run nightly-2025-11-01 rustfmt --version &>/dev/null; then
    exec rustup run nightly-2025-11-01 rustfmt "$@"
else
    exec rustfmt "$@"
fi
