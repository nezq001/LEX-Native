use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};
use windows::{core::PCWSTR, Win32::Security::Cryptography::*};

use crate::web_http;

pub(crate) const REPOSITORY: &str = "nezq001/lex";
const MAX_INSTALLER: u64 = 150_000_000;
const MODULUS: &str = include_str!("release_public_key.txt");

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    bytes: u64,
    file: String,
    product: String,
    sha256: String,
    version: String,
    signature: String,
}

#[derive(Clone)]
pub(crate) struct Update {
    manifest: Manifest,
    installer: url::Url,
}

impl Update {
    pub(crate) fn version(&self) -> &str {
        &self.manifest.version
    }
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    state: String,
    size: u64,
    browser_download_url: String,
    digest: Option<String>,
}

pub(crate) fn check() -> io::Result<Option<Update>> {
    let path = format!("/repos/{REPOSITORY}/releases?per_page=20");
    let releases = match web_http::get(
        "api.github.com",
        &path,
        Some("Accept: application/vnd.github+json\r\n"),
    ) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(error)
            if error.to_string().ends_with("HTTP 403")
                || error.to_string().ends_with("HTTP 429") =>
        {
            releases_from_feed()?
        }
        Err(error) => return Err(error),
    };
    let running = version(crate::VERSION).ok_or_else(|| failure("Неверная версия приложения"))?;
    let mut candidates = releases
        .into_iter()
        .filter_map(|release| {
            let tag = release
                .tag_name
                .strip_prefix('v')
                .unwrap_or(&release.tag_name);
            let candidate = version(tag)?;
            (!release.prerelease && !release.draft && candidate > running)
                .then_some((candidate, release))
        })
        .collect::<Vec<_>>();
    candidates.sort_unstable_by_key(|(version, _)| std::cmp::Reverse(*version));
    for (_, release) in candidates {
        let ver = release
            .tag_name
            .strip_prefix('v')
            .unwrap_or(&release.tag_name);
        let name = format!("LEX-Native-{ver}-Update-Setup.exe");
        let manifest_name = format!("LEX-Native-{ver}-Update-Setup.json");
        let Some(package) = unique_asset(&release, &name) else {
            continue;
        };
        let Some(description) = unique_asset(&release, &manifest_name) else {
            return Err(failure(
                "В выпуске отсутствует подписанное описание обновления",
            ));
        };
        if !(1..=MAX_INSTALLER).contains(&package.size) || !(1..=8192).contains(&description.size) {
            return Err(failure(
                "Размеры файлов обновления вне допустимого диапазона",
            ));
        }
        let installer = asset_url(&release, package)?;
        let mut bytes = Vec::new();
        web_http::github_download(
            asset_url(&release, description)?,
            description.size,
            &mut bytes,
            true,
        )?;
        let value: Value = serde_json::from_slice(&bytes)?;
        let manifest: Manifest = serde_json::from_value(value.clone())?;
        if manifest.product != "LEX Native"
            || manifest.version != ver
            || manifest.file != name
            || manifest.bytes != package.size
            || manifest.sha256.len() != 64
            || !manifest
                .sha256
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
            || package
                .digest
                .as_ref()
                .is_some_and(|digest| *digest != format!("sha256:{}", manifest.sha256))
        {
            return Err(failure(
                "Файлы выпуска не совпадают с подписанным описанием",
            ));
        }
        verify_signature(value, &manifest.signature)?;
        return Ok(Some(Update {
            manifest,
            installer,
        }));
    }
    Ok(None)
}

fn releases_from_feed() -> io::Result<Vec<Release>> {
    let prefix = format!("https://github.com/{REPOSITORY}/releases/tag/");
    let feed = web_http::get("github.com", &format!("/{REPOSITORY}/releases.atom"), None)?;
    let feed = String::from_utf8(feed).map_err(io::Error::other)?;
    let running = version(crate::VERSION).ok_or_else(|| failure("Неверная версия приложения"))?;
    let mut releases = Vec::new();
    for line in feed.lines() {
        let Some((_, rest)) = line.split_once(&prefix) else {
            continue;
        };
        let Some((tag, _)) = rest.split_once('"') else {
            continue;
        };
        let plain = tag.strip_prefix('v').unwrap_or(tag);
        if version(plain).is_none_or(|candidate| candidate <= running)
            || releases
                .iter()
                .any(|release: &Release| release.tag_name == tag)
        {
            continue;
        }
        let links = web_http::get(
            "github.com",
            &format!("/{REPOSITORY}/releases/expanded_assets/{tag}"),
            None,
        )?;
        let links = String::from_utf8(links).map_err(io::Error::other)?;
        let installer_name = format!("LEX-Native-{plain}-Update-Setup.exe");
        let manifest_name = format!("LEX-Native-{plain}-Update-Setup.json");
        let prefix = format!("/{REPOSITORY}/releases/download/{tag}/");
        let base = format!("https://github.com{prefix}");
        if !links.contains(&format!("{prefix}{installer_name}\""))
            || !links.contains(&format!("{prefix}{manifest_name}\""))
        {
            continue;
        }
        let mut bytes = Vec::new();
        web_http::github_download(
            url::Url::parse(&format!("{base}{manifest_name}")).map_err(io::Error::other)?,
            8192,
            &mut bytes,
            false,
        )?;
        let value: Value = serde_json::from_slice(&bytes)?;
        let manifest: Manifest = serde_json::from_value(value.clone())?;
        verify_signature(value, &manifest.signature)?;
        releases.push(Release {
            tag_name: tag.to_owned(),
            draft: false,
            prerelease: false,
            assets: vec![
                Asset {
                    name: installer_name.clone(),
                    state: "uploaded".into(),
                    size: manifest.bytes,
                    browser_download_url: format!("{base}{installer_name}"),
                    digest: None,
                },
                Asset {
                    name: manifest_name.clone(),
                    state: "uploaded".into(),
                    size: bytes.len() as u64,
                    browser_download_url: format!("{base}{manifest_name}"),
                    digest: None,
                },
            ],
        });
    }
    Ok(releases)
}

pub fn verify_package(description: &Path, setup: &Path) -> io::Result<()> {
    if fs::metadata(description)?.len() > 8192 {
        return Err(failure("Слишком большое описание обновления"));
    }
    let value: Value = serde_json::from_slice(&fs::read(description)?)?;
    let manifest: Manifest = serde_json::from_value(value.clone())?;
    verify_signature(value, &manifest.signature)?;
    let is_package = setup.file_name().and_then(|name| name.to_str())
        == Some(manifest.file.as_str())
        && manifest.product == "LEX Native"
        && version(&manifest.version).is_some()
        && manifest.file == format!("LEX-Native-{}-Update-Setup.exe", manifest.version);
    if !is_package
        || fs::metadata(setup)?.len() != manifest.bytes
        || hash_file(setup)? != manifest.sha256
    {
        return Err(failure("Пакет не совпадает с подписанным манифестом"));
    }
    Ok(())
}

pub(crate) fn install(update: &Update, profile: &Path) -> io::Result<()> {
    let install = std::env::current_exe()?
        .parent()
        .ok_or_else(|| failure("Не найдена папка приложения"))?
        .to_owned();
    if !install.join("VERSION.txt").is_file() {
        return Err(failure(
            "Встроенное обновление доступно для установленной копии",
        ));
    }
    let staging = profile.join("updates");
    fs::create_dir_all(&staging)?;
    let directory = unique_download_dir(&staging)?;
    let setup = directory.join(&update.manifest.file);
    let result = (|| {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&setup)?;
        web_http::github_download(
            update.installer.clone(),
            update.manifest.bytes,
            &mut file,
            true,
        )?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        if hash_file(&setup)? != update.manifest.sha256 {
            return Err(failure("Контрольная сумма установщика не совпадает"));
        }
        launch(&setup, &install, &directory)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&setup);
        let _ = fs::remove_dir(&directory);
    }
    result
}

fn launch(setup: &Path, install: &Path, directory: &Path) -> io::Result<()> {
    let mut path = std::ffi::OsString::from("/DIR=");
    path.push(install);
    let mut log = std::ffi::OsString::from("/LOG=");
    log.push(directory.join("installer.log"));
    std::process::Command::new(setup)
        .args([
            "/VERYSILENT",
            "/SUPPRESSMSGBOXES",
            "/NORESTART",
            "/NOCANCEL",
            "/LEX_RESTART=1",
        ])
        .arg(path)
        .arg(log)
        .current_dir(directory)
        .spawn()?;
    Ok(())
}

fn unique_download_dir(root: &Path) -> io::Result<PathBuf> {
    let mut random = [0; 16];
    unsafe { BCryptGenRandom(None, &mut random, BCRYPT_USE_SYSTEM_PREFERRED_RNG) }
        .ok()
        .map_err(io::Error::other)?;
    let path = root.join(hex(&random));
    fs::create_dir(&path)?;
    Ok(path)
}

fn asset_url(release: &Release, asset: &Asset) -> io::Result<url::Url> {
    let expected = format!(
        "https://github.com/{REPOSITORY}/releases/download/{}/{}",
        release.tag_name, asset.name
    );
    if asset.browser_download_url != expected {
        return Err(failure("Адрес файла не принадлежит выбранному выпуску"));
    }
    url::Url::parse(&expected).map_err(io::Error::other)
}

fn unique_asset<'a>(release: &'a Release, name: &str) -> Option<&'a Asset> {
    let mut assets = release
        .assets
        .iter()
        .filter(|asset| asset.name == name && asset.state == "uploaded");
    let first = assets.next()?;
    assets.next().is_none().then_some(first)
}

fn version(value: &str) -> Option<[u32; 3]> {
    let parts = value.split('.').collect::<Vec<_>>();
    if parts.len() != 3
        || parts
            .iter()
            .any(|part| part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    Some([
        parts[0].parse().ok()?,
        parts[1].parse().ok()?,
        parts[2].parse().ok()?,
    ])
}

fn failure(message: &str) -> io::Error {
    io::Error::other(message)
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        output.push(char::from(DIGITS[usize::from(byte >> 4)]));
        output.push(char::from(DIGITS[usize::from(byte & 15)]));
    }
    output
}

struct Algorithm(BCRYPT_ALG_HANDLE);
impl Algorithm {
    fn open(name: PCWSTR) -> io::Result<Self> {
        let mut handle = BCRYPT_ALG_HANDLE::default();
        unsafe {
            BCryptOpenAlgorithmProvider(
                &mut handle,
                name,
                None,
                BCRYPT_OPEN_ALGORITHM_PROVIDER_FLAGS(0),
            )
        }
        .ok()
        .map_err(io::Error::other)?;
        Ok(Self(handle))
    }
}
impl Drop for Algorithm {
    fn drop(&mut self) {
        unsafe {
            BCryptCloseAlgorithmProvider(self.0, 0);
        }
    }
}

fn hash_file(path: &Path) -> io::Result<String> {
    hash_reader(File::open(path)?)
}

pub(crate) fn hash_reader(mut reader: impl Read) -> io::Result<String> {
    struct Hash(BCRYPT_HASH_HANDLE);
    impl Drop for Hash {
        fn drop(&mut self) {
            unsafe {
                BCryptDestroyHash(self.0);
            }
        }
    }
    let alg = Algorithm::open(BCRYPT_SHA256_ALGORITHM)?;
    let mut handle = BCRYPT_HASH_HANDLE::default();
    unsafe { BCryptCreateHash(alg.0, &mut handle, None, None, 0) }
        .ok()
        .map_err(io::Error::other)?;
    let hash = Hash(handle);
    let mut buffer = vec![0; 128 * 1024];
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        unsafe { BCryptHashData(hash.0, &buffer[..count], 0) }
            .ok()
            .map_err(io::Error::other)?;
    }
    let mut digest = [0; 32];
    unsafe { BCryptFinishHash(hash.0, &mut digest, 0) }
        .ok()
        .map_err(io::Error::other)?;
    Ok(hex(&digest))
}

fn verify_signature(mut value: Value, encoded: &str) -> io::Result<()> {
    let signature = STANDARD.decode(encoded).map_err(io::Error::other)?;
    let modulus = STANDARD.decode(MODULUS.trim()).map_err(io::Error::other)?;
    value
        .as_object_mut()
        .ok_or_else(|| failure("Неверное описание обновления"))?
        .remove("signature");
    let canonical = serde_json::to_vec(&value)?;
    if signature.len() != 384 || modulus.len() != 384 || !canonical.is_ascii() {
        return Err(failure("Недействительная подпись обновления"));
    }
    let alg = Algorithm::open(BCRYPT_SHA256_ALGORITHM)?;
    let mut hash = [0; 32];
    unsafe { BCryptHash(alg.0, None, &canonical, &mut hash) }
        .ok()
        .map_err(io::Error::other)?;
    let rsa = Algorithm::open(BCRYPT_RSA_ALGORITHM)?;
    let mut blob = Vec::with_capacity(411);
    for field in [0x3141_5352u32, 3072, 3, 384, 0, 0] {
        blob.extend(field.to_le_bytes());
    }
    blob.extend([1, 0, 1]);
    blob.extend(modulus);
    let mut key = BCRYPT_KEY_HANDLE::default();
    unsafe { BCryptImportKeyPair(rsa.0, None, BCRYPT_RSAPUBLIC_BLOB, &mut key, &blob, 0) }
        .ok()
        .map_err(io::Error::other)?;
    let padding = BCRYPT_PKCS1_PADDING_INFO {
        pszAlgId: BCRYPT_SHA256_ALGORITHM,
    };
    let result = unsafe {
        let result = BCryptVerifySignature(
            key,
            Some((&padding as *const BCRYPT_PKCS1_PADDING_INFO).cast()),
            &hash,
            &signature,
            BCRYPT_PAD_PKCS1,
        );
        BCryptDestroyKey(key);
        result
    };
    result
        .ok()
        .map_err(|_| failure("Недействительная подпись обновления"))
}

// Candidate for lifecycle tests only: never downloaded or installed.
#[cfg(test)]
pub(crate) fn fixture_update() -> Update {
    Update {
        manifest: Manifest { bytes: 1, file: "LEX-Native-9.9.9-Update-Setup.exe".into(), product: "LEX Native".into(),
            sha256: "0".repeat(64), version: "9.9.9".into(), signature: String::new() },
        installer: "https://github.com/nezq001/lex/releases/download/v9.9.9/LEX-Native-9.9.9-Update-Setup.exe".parse().unwrap(),
    }
}
