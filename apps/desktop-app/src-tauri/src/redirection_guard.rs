//! Restart from Explorer when this process inherited RedirectionGuard.
//!
//! Windows' `ProcessRedirectionTrustPolicy` mitigation makes a process refuse
//! to traverse junctions created by non-administrators, and it is inherited by
//! every child. When the updater's installer relaunches the app, the app picks
//! the mitigation up from the installer, and so does every shell it starts:
//! pnpm's `node_modules` (all junctions) then fails with "The path cannot be
//! traversed because it contains an untrusted mount point".
//!
//! A process cannot turn the mitigation off for itself, so the only fix is to
//! start again from a clean parent. Handing our own path to `explorer.exe`
//! makes the running shell launch the app, the same as a Start-menu click.
//! See `.docs/redirection-guard-relaunch.md`.

#[cfg(all(windows, not(debug_assertions)))]
pub fn relaunch_if_enforced() {
    use std::time::{Duration, SystemTime};
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetProcessMitigationPolicy, ProcessRedirectionTrustPolicy,
    };

    // PROCESS_MITIGATION_REDIRECTION_TRUST_POLICY is a single DWORD of flags;
    // bit 0 is EnforceRedirectionTrust (bit 1, audit only, is harmless).
    let mut flags: u32 = 0;
    let ok = unsafe {
        GetProcessMitigationPolicy(
            GetCurrentProcess(),
            ProcessRedirectionTrustPolicy,
            (&mut flags as *mut u32).cast(),
            std::mem::size_of::<u32>(),
        )
    };
    if ok == 0 || flags & 1 == 0 {
        return;
    }

    // Loop guard: if the relaunched copy still has the mitigation (some other
    // policy forces it), run as-is instead of bouncing forever.
    let marker = std::env::temp_dir().join("senju-term-redirection-relaunch");
    let recent = std::fs::metadata(&marker)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .is_some_and(|age| age < Duration::from_secs(30));
    if recent {
        return;
    }
    let _ = std::fs::write(&marker, b"");

    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let windir = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    let explorer = std::path::Path::new(&windir).join("explorer.exe");
    if std::process::Command::new(explorer).arg(&exe).spawn().is_ok() {
        std::process::exit(0);
    }
}

#[cfg(not(all(windows, not(debug_assertions))))]
pub fn relaunch_if_enforced() {}
