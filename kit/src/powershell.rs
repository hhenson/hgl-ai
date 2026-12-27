//! PowerShell invocation shared by builder and tester processes.

pub const ARGS: &[&str] = &[
    "-NoProfile",
    "-NonInteractive",
    "-ExecutionPolicy",
    "Bypass",
    "-EncodedCommand",
];

/// PowerShell consumes the command as base64 of UTF-16LE.
pub fn encode_ps(script: &str) -> String {
    let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    crate::way::encode(&utf16)
}

/// Preserve native exit status and fail on a failed cmdlet too.
pub fn step_script(run: &str) -> String {
    format!(
        "$global:LASTEXITCODE = 0\n{run}\nif (-not $?) {{ if ($LASTEXITCODE) {{ exit $LASTEXITCODE }} else {{ exit 1 }} }}\nexit $LASTEXITCODE"
    )
}
