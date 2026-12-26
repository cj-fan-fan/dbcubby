//! Taking away and giving back access to files, and links, on both systems: the tests that need
//! a folder nobody can write to, or a link out of a project, run on Windows too.
#![allow(dead_code)]

use std::path::Path;

#[cfg(unix)]
pub fn set_mode(p: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode))
}

/// Windows has no modes: the owner's bits become a "deny" entry for this user (which counts
/// before every "allow"), the others' bits an "allow" for everyone.
#[cfg(windows)]
pub fn set_mode(p: &Path, mode: u32) -> std::io::Result<()> {
    let me = std::env::var("USERNAME").expect("USERNAME");
    icacls(p, &["/remove:d", &me])?;
    icacls(p, &["/remove:g", EVERYONE])?;
    let mut no = Vec::new();
    if mode & 0o200 == 0 {
        // New files, new folders, deleting what is inside.
        no.extend(["WD", "AD", "DC"]);
    }
    if mode & 0o400 == 0 {
        no.push("RD");
    }
    if !no.is_empty() {
        icacls(p, &["/deny", &format!("{me}:({})", no.join(","))])?;
    }
    if mode & 0o055 != 0 {
        icacls(p, &["/grant", &format!("{EVERYONE}:(OI)(CI)(RX)")])?;
    }
    Ok(())
}

#[cfg(windows)]
const EVERYONE: &str = "*S-1-1-0";

#[cfg(windows)]
fn icacls(p: &Path, args: &[&str]) -> std::io::Result<()> {
    // Absolute: it takes `/tmp/…` for an option.
    let o = std::process::Command::new("icacls").arg(std::path::absolute(p)?).args(args).output()?;
    if !o.status.success() {
        return Err(std::io::Error::other(format!("icacls {args:?}: {}", String::from_utf8_lossy(&o.stderr))));
    }
    Ok(())
}

/// A link to a folder. Windows: a junction, which every user may make (links to files need an
/// administrator there).
pub fn link_dir(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    {
        let o = std::process::Command::new("cmd").args(["/d", "/c", "mklink", "/J"]).arg(link).arg(target).output().unwrap();
        assert!(o.status.success(), "mklink: {}", String::from_utf8_lossy(&o.stderr));
    }
}
