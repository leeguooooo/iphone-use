//! Apple's developer disk image: without it the phone offers neither its
//! screen contents nor input. The phone forgets it at every restart.
//!
//! Xcode brings a copy. Without Xcode the image comes from a public
//! collection, and only after the user agreed: it is Apple's, so this project
//! neither ships nor hosts it. Each file must match the hash recorded here.

use idevice::{services::cryptexd::Cryptex1Assets, tss::select_cryptex_build_identity};
use sha2::{Digest as _, Sha256};
use std::{
    io::Write as _,
    os::unix::fs::{DirBuilderExt as _, PermissionsExt as _},
    path::{Path, PathBuf},
    time::Duration,
};

/// Where Xcode keeps its copy.
pub const XCODE: &str = "/Library/Developer/DeveloperDiskImages/iOS_DDI/Restore";
/// The collection the files come from, for people to look at.
pub const SOURCE: &str = "https://github.com/doronz88/DeveloperDiskImage";
/// One commit of it (tag ddi-27B52), so that the files cannot change.
const FILES: &str = "https://raw.githubusercontent.com/doronz88/DeveloperDiskImage/a9ae4c1c47105d195d860badf04c0e2a835b99d8/PersonalizedImages/Xcode_iOS_DDI_Cryptex";
pub const BUILD: &str = "27B52";

const MANIFEST: &str = "BuildManifest.plist";
const IMAGE: &str = "Image.dmg";
const TRUST: &str = "Image.dmg.trustcache";
const INFO: &str = "Image.dmg.cryptex_info";
const HASH: &str = "Image.dmg.root_hash";
/// Name and SHA-256. The last four are the same bytes as in Xcode's own copy
/// of this build; the manifest differs from Xcode's only in its file names.
const PINS: [(&str, &str); 5] = [
    (MANIFEST, "537391eb2f37e604fc693f422c1568af97220067853e663391ba3e8258569d6e"),
    (IMAGE, "500d4139f7963650e6c796d950267ed38909e7d183ad26bba073257529bfe173"),
    (TRUST, "2719aa3f1c99245432512116fb8a56d55ec224c706e545772d4c17c1233ac475"),
    (INFO, "0180ee20ce5daa7978fe38f24c742361726789ea6af82c3c1d2afc480734a531"),
    (HASH, "5f3281961396be5fe008e11641ffc25c7db24c11d3789ff0c4ff0fa6d47b94ca"),
];
/// The largest file has 17 MB.
const MOST: usize = 64 << 20;

fn matches(bytes: &[u8], pin: &str) -> bool {
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect::<String>() == pin
}

pub fn default_folder() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").filter(|home| !home.is_empty())?;
    Some(Path::new(&home).join(".iphone-use/ddi/cryptex").join(BUILD))
}

/// Xcode's copy, if there is one that can be used.
pub async fn from_xcode() -> Option<Cryptex1Assets> {
    Cryptex1Assets::load(XCODE).await.ok()
}

fn assemble(mut file: impl FnMut(&str) -> Option<Vec<u8>>) -> Option<Cryptex1Assets> {
    let manifest: plist::Dictionary = plist::from_bytes(&file(MANIFEST)?).ok()?;
    let identity = select_cryptex_build_identity(&manifest).ok()?.clone();
    Some(Cryptex1Assets::from_parts(file(IMAGE)?, file(TRUST)?, file(INFO)?, file(HASH)?, identity))
}

/// An earlier download. Files that are missing or changed do not count.
pub fn from_folder(folder: &Path) -> Option<Cryptex1Assets> {
    assemble(|name| {
        let pin = PINS.iter().find(|(pinned, _)| *pinned == name)?.1;
        std::fs::read(folder.join(name)).ok().filter(|bytes| matches(bytes, pin))
    })
}

/// What the user agrees to before anything is downloaded.
pub fn notice(folder: &Path) -> String {
    format!(
        "Your iPhone needs Apple's developer disk image, and this Mac has no copy from Xcode.\n\
         It can be downloaded (about 18 MB) by this Mac from a public collection:\n  {SOURCE} (build {BUILD})\n\
         The image is Apple's software. iphone-use does not ship or host it, and the collection is not Apple's.\n\
         Each file is checked against a recorded SHA-256; if one differs, nothing is mounted.\n\
         It is kept in {} for the next time the phone restarts.\n\
         To mount it, this Mac asks Apple to sign it for your phone, which sends Apple the phone's chip identifiers.",
        folder.display()
    )
}

/// Downloads into `folder`. Call this only after the user agreed.
pub async fn download(folder: &Path) -> Result<Cryptex1Assets, String> {
    download_from(FILES, &PINS, folder).await?;
    from_folder(folder).ok_or_else(|| "the downloaded developer image cannot be used".into())
}

/// Nothing is written unless every file is right.
async fn download_from(base: &str, pins: &[(&str, &str)], folder: &Path) -> Result<(), String> {
    let client = reqwest::Client::builder()
        .user_agent("iphone-use")
        .connect_timeout(Duration::from_secs(20))
        .timeout(Duration::from_secs(600))
        .build()
        .map_err(|error| error.to_string())?;
    let mut files = Vec::new();
    for (name, pin) in pins {
        let failed = |why: String| format!("downloading {name}: {why}");
        let response = client.get(format!("{base}/{name}")).send().await;
        let mut response = response.and_then(|response| response.error_for_status()).map_err(|error| failed(error.to_string()))?;
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|error| failed(error.to_string()))? {
            bytes.extend_from_slice(&chunk);
            if bytes.len() > MOST { return Err(failed("the file is too large".into())) }
        }
        if !matches(&bytes, pin) { return Err(failed("it is not the recorded file (SHA-256 differs); nothing was kept".into())) }
        files.push((name, bytes));
    }
    let kept = |error: std::io::Error| format!("keeping the image in {}: {error}", folder.display());
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(folder).map_err(kept)?;
    for (name, bytes) in files {
        // Under another name first: a half-written file never has the real one.
        let part = folder.join(format!(".{name}.{}", std::process::id()));
        let written = std::fs::File::create(&part).and_then(|mut file| {
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            std::fs::rename(&part, folder.join(name))
        });
        if let Err(error) = written {
            let _ = std::fs::remove_file(&part);
            return Err(kept(error));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // SHA-256 of "one" and "two".
    const ONE: &str = "7692c3ad3540bb803c020b3aee66cd8887123234ea0c6e7143c0add73ff431ed";
    const TWO: &str = "3fc4ccfe745870e2c0d99f71f30ff0656c8dedd41cc1d7d3d376b0dbe685e2f3";

    async fn site() -> String {
        let router = axum::Router::new()
            .route("/a", axum::routing::get(async || "one"))
            .route("/b", axum::routing::get(async || "two"));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });
        base
    }

    #[tokio::test]
    async fn the_right_files_are_kept_for_this_user_only() {
        let (base, dir) = (site().await, tempfile::tempdir().unwrap());
        let folder = dir.path().join("x/y");
        download_from(&base, &[("a", ONE), ("b", TWO)], &folder).await.unwrap();
        assert_eq!(std::fs::read(folder.join("b")).unwrap(), b"two");
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 2);
        assert_eq!(std::fs::metadata(folder.join("a")).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[tokio::test]
    async fn one_wrong_or_missing_file_and_nothing_is_kept() {
        let (base, dir) = (site().await, tempfile::tempdir().unwrap());
        let folder = dir.path().join("x");
        let wrong = download_from(&base, &[("a", ONE), ("b", ONE)], &folder).await.unwrap_err();
        assert!(wrong.contains("SHA-256"), "{wrong}");
        assert!(download_from(&base, &[("a", ONE), ("c", ONE)], &folder).await.unwrap_err().contains("404"));
        assert!(!folder.exists());
    }

    #[tokio::test]
    #[ignore = "downloads 18 MB"]
    async fn the_recorded_files_are_still_there() {
        let dir = tempfile::tempdir().unwrap();
        let image = download(dir.path()).await.unwrap();
        assert!(image.nonce_domain().is_ok() && image.cryptex1_properties().is_ok());
    }

    #[test]
    fn a_changed_or_missing_copy_is_not_used() {
        let dir = tempfile::tempdir().unwrap();
        assert!(from_folder(dir.path()).is_none());
        for (name, _) in PINS { std::fs::write(dir.path().join(name), "changed").unwrap() }
        assert!(from_folder(dir.path()).is_none());
        assert!(PINS.iter().all(|(_, pin)| pin.len() == 64));
    }

    #[test]
    fn the_notice_names_the_source_the_owner_and_what_is_sent() {
        let text = notice(Path::new("/keep"));
        for part in [SOURCE, "Apple's software", "does not ship or host", "SHA-256", "/keep", "chip identifiers"] {
            assert!(text.contains(part), "{part}");
        }
    }
}
