// Which kind of build this is (2.0.0). `build.rs` reads this file with `include!` and the app's
// tests test it, so it has no inner attributes and needs nothing from the app.
//
// - "official": made by the packaging scripts (scripts/release.sh, scripts/windows-package.sh),
//   which set DBCUBBY_OFFICIAL=1. It has the public key and updates from the public repository;
//   scripts/check-build.sh and the signing tool accept only this one.
// - "UPDATE-CHECK": scripts/update-check-build.sh (DBCUBBY_UPDATE_CHECK=1), the official build
//   with a lower version, to try a real update once. Never published.
// - "self-built": everything else, development builds, tests, and anybody's own build from the
//   source. It gets no key: it doesn't look for updates and can't take one, so an official
//   package never replaces a program somebody changed and built themselves.
//
// Test builds (`--features update-test`) don't come here: they say UPDATE-TEST.

/// The kind, from DBCUBBY_UPDATE_CHECK (set or not) and DBCUBBY_OFFICIAL (its value, if set).
/// An error says why the two can't be used like that.
pub fn build_kind(update_check: bool, official: Option<&str>) -> Result<&'static str, &'static str> {
    match (update_check, official) {
        (_, Some(v)) if v != "1" => Err("DBCUBBY_OFFICIAL 只能设成 1（正式打包的脚本会设），或者不设"),
        (true, Some(_)) => Err("DBCUBBY_UPDATE_CHECK 和 DBCUBBY_OFFICIAL 不能一起设：试更新用的包不是正式版"),
        (true, None) => Ok("UPDATE-CHECK"),
        (false, Some(_)) => Ok("official"),
        (false, None) => Ok("self-built"),
    }
}
