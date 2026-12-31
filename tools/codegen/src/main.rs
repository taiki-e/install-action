// SPDX-License-Identifier: Apache-2.0 OR MIT

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    env,
    ffi::OsStr,
    fmt::Write as _,
    io::{BufReader, Read as _},
    path::{Path, PathBuf},
    sync::{LazyLock, RwLock},
    time::Duration,
};

use aws_lc_rs::digest;
use fs_err as fs;
use install_action_internal_codegen::{
    BaseManifest, HostPlatform, Manifest, ManifestDownloadInfo, ManifestRef, ManifestTemplate,
    ManifestTemplateDownloadInfo, Manifests, SigningKind, Version, workspace_root,
};
use serde::de::DeserializeOwned;
use test_helper::process::{CommandExt as _, cmd};

const DEFAULT_COOLDOWN: u64 = 24;

fn main() {
    let args: Vec<_> = env::args().skip(1).collect();
    if args.is_empty() || args.iter().any(|arg| arg.starts_with('-')) {
        println!(
            "USAGE: cargo run --manifest-path tools/codegen/Cargo.toml --release -- <PACKAGE> [VERSION_REQ]"
        );
        std::process::exit(1);
    }
    let package = &*args[0];
    let version_req = args.get(1);
    let version_req_given = version_req.is_some();
    let skip_existing_manifest_versions = std::env::var("SKIP_EXISTING_MANIFEST_VERSIONS").is_ok();

    let workspace_root = workspace_root();
    let manifest_path = &workspace_root.join("manifests").join(format!("{package}.json"));
    let mut base_info: BaseManifest = serde_json::from_slice(
        &fs::read(workspace_root.join("tools/codegen/base").join(format!("{package}.json")))
            .unwrap(),
    )
    .unwrap();
    base_info.validate();
    if let Some(reason) = &base_info.deprecated {
        assert!(manifest_path.is_file(), "missing manifest for deprecated tool {package}");
        eprintln!("skipping deprecated tool {package} ({reason})");
        return;
    }

    let download_cache_dir = &workspace_root.join("tools/codegen/tmp/cache").join(package);
    fs::create_dir_all(manifest_path.parent().unwrap()).unwrap();
    fs::create_dir_all(download_cache_dir).unwrap();
    eprintln!("download cache: {}", download_cache_dir.display());

    let repo = base_info
        .repository
        .strip_prefix(GITHUB_START)
        .expect("repository must start with https://github.com/");

    eprintln!("downloading metadata from {GITHUB_API_START}repos/{repo}");

    let before = jiff::Timestamp::now() - Duration::from_hours(DEFAULT_COOLDOWN);
    eprintln!("downloading releases from {GITHUB_API_START}repos/{repo}/releases");
    let mut releases: github::Releases = vec![];
    // GitHub API returns up to 100 results at a time. If the number of releases
    // is greater than 100, multiple fetches are needed.
    for page in 1.. {
        let per_page = 100;
        let mut r: github::Releases = download_json(&format!(
            "{GITHUB_API_START}repos/{repo}/releases?per_page={per_page}&page={page}"
        ));
        // Even a latest update needs older pages to find missing releases.
        if r.len() < per_page {
            releases.append(&mut r);
            break;
        }
        releases.append(&mut r);
    }
    let releases: BTreeMap<_, _> = releases
        .iter()
        .filter_map(|release| {
            if release.prerelease {
                return None;
            }
            let mut version = None;
            for tag_prefix in base_info.tag_prefix.as_slice() {
                if let Some(v) = release.tag_name.strip_prefix(tag_prefix) {
                    version = Some(v);
                    break;
                }
            }
            let version = version?;
            let mut semver_version = version.parse::<semver::Version>();
            if semver_version.is_err()
                && let Some(default_major_version) = &base_info.default_major_version
            {
                semver_version = format!("{default_major_version}.{version}").parse();
            }
            let semver_version = semver_version.ok()?;
            if base_info.ignore.contains(&semver_version) {
                return None;
            }
            Some((Reverse(semver_version), (version, release)))
        })
        .collect();

    let mut crates_io_info = None;
    base_info.rust_crate = base_info
        .rust_crate
        .as_ref()
        .map(|s| replace_vars(s, package, None, None, base_info.rust_crate.as_deref()));
    if let Some(crate_name) = &base_info.rust_crate {
        eprintln!("downloading crate info from https://crates.io/api/v1/crates/{crate_name}");
        let info: crates_io::Crate =
            download_json(&format!("https://crates.io/api/v1/crates/{crate_name}"));

        if let Some(crate_repository) = info.crate_.repository.clone() {
            if !crate_repository.to_lowercase().starts_with(&base_info.repository.to_lowercase()) {
                panic!("repository {crate_repository} from crates.io differs from base manifest");
            }
        } else {
            panic!("crate metadata does not include a repository");
        }

        crates_io_info = Some(info);
    }

    let mut manifests: Manifests = Manifests::default();
    let mut semver_versions = BTreeSet::new();
    let mut has_build_metadata = false;

    let mut latest_only = false;
    if let Some(version_range) = &base_info.version_range
        && (version_range == "latest"
            || version_range.starts_with('=') && !version_range.contains(','))
    {
        latest_only = true;
    }

    let has_manifest = manifest_path.is_file();
    if has_manifest {
        println!("loading pre-existing manifest {}", manifest_path.display());
        match serde_json::from_slice(&fs::read(manifest_path).unwrap()) {
            Ok(m) => {
                manifests = m;
                manifests.map.retain(|v, m| match v.0.to_semver() {
                    Some(v) => releases.contains_key(&Reverse(v.clone())),
                    None => {
                        let ManifestRef::Ref { version } = m else { unreachable!() };
                        releases.contains_key(&Reverse(version.to_semver().unwrap()))
                    }
                });
                if let Some(template) = &manifests.template {
                    for (k, manifest) in &mut manifests.map {
                        let ManifestRef::Real(manifest) = manifest else {
                            continue;
                        };
                        let version = &*k.0.to_string();
                        #[allow(clippy::literal_string_with_formatting_args)]
                        for (platform, d) in &mut manifest.download_info {
                            let template = &template.download_info[platform];
                            d.url = Some(template.url.replace("${version}", version));
                            d.bin = template
                                .bin
                                .as_ref()
                                .map(|s| s.map(|s| s.replace("${version}", version)));
                        }
                    }
                }
                manifests.template = None;
            }
            Err(e) => eprintln!("failed to load old manifest: {e}"),
        }
    }

    let check_missing =
        has_manifest && !latest_only && version_req.is_some_and(|req| req == "latest");
    let version_range = base_info.version_range.as_deref().unwrap_or(">= 0.0.1"); // HACK: ignore pre-releases
    let version_req: semver::VersionReq = match version_req {
        _ if latest_only => {
            if version_range == "latest" {
                // Exclude very recently released version from candidate for latest version.
                let req = format!(
                    "={}",
                    releases.iter().find(|r| r.1.1.published_at <= before).unwrap().0.0
                )
                .parse()
                .unwrap();
                eprintln!("update manifest for versions '{req}'");
                req
            } else {
                version_range.parse().unwrap()
            }
        }
        None => version_range.parse().unwrap(),
        Some(version_req) => {
            for version in manifests.map.keys() {
                let Some(semver_version) = version.0.to_semver() else {
                    continue;
                };
                if check_missing && !semver_version.build.is_empty() {
                    continue;
                }
                has_build_metadata |= !semver_version.build.is_empty();
                if semver_version.pre.is_empty() {
                    semver_versions.insert(semver_version.clone());
                }
            }

            let req = if check_missing {
                version_range.parse().unwrap()
            } else if version_req == "latest" {
                format!("={}", releases.first_key_value().unwrap().0.0).parse().unwrap()
            } else {
                version_req.parse().unwrap()
            };
            eprintln!("update manifest for versions '{req}'");
            req
        }
    };

    let signing_version_req: Option<semver::VersionReq> =
        base_info.signing.as_ref().map(|signing| {
            match &signing.version_range {
                Some(version_range) => version_range.parse().unwrap(),
                None => ">= 0.0.1".parse().unwrap(), // HACK: ignore pre-releases
            }
        });

    // Recheck the highest recorded version even if we find newer releases first.
    let existing_head = semver_versions.iter().rev().find(|v| version_req.matches(v)).cloned();
    let mut buf = vec![];
    let mut buf2 = vec![];
    for (Reverse(semver_version), (version, release)) in &releases {
        if !version_req.matches(semver_version) {
            continue;
        }

        // Backfilling a version with build metadata would disable all version aliases.
        if (check_missing || base_info.rust_crate.as_deref() == Some("xbuild"))
            && !semver_version.build.is_empty()
        {
            continue;
        }

        let reverse_semver = Reverse(semver_version.clone().into());
        let backfill = check_missing && existing_head.as_ref().is_some_and(|v| semver_version < v);
        if backfill && manifests.map.contains_key(&reverse_semver) {
            continue;
        }

        let existing_manifest = manifests.map.get(&reverse_semver).cloned();

        if skip_existing_manifest_versions && existing_manifest.is_some() {
            eprintln!("Skipping {semver_version} already in manifest");
            continue;
        }

        // An older release can appear before the crate providing its verification key.
        if backfill
            && signing_version_req.as_ref().is_some_and(|req| req.matches(semver_version))
            && (package == "mise"
                || base_info.signing.as_ref().unwrap().kind == SigningKind::MinisignBinstall)
            && crates_io_info
                .as_ref()
                .is_some_and(|info| !info.versions.iter().any(|v| v.num == *semver_version))
        {
            continue;
        }

        let mut verified_checksum: Option<Vec<_>> = None;
        match &base_info.signing {
            Some(signing) => {
                if let SigningKind::Custom = signing.kind {
                    match package {
                        _ if !signing_version_req.as_ref().unwrap().matches(semver_version) => {}
                        "mise" => {
                            // Refs: https://github.com/jdx/mise/blob/v2026.3.9/src/minisign.rs
                            let crates_io_info = crates_io_info.as_ref().unwrap();
                            let [checksum, sig] =
                                ["SHASUMS256.txt", "SHASUMS256.txt.minisig"].map(|f| {
                                    let Some(asset) =
                                        release.assets.iter().find(|asset| asset.name == f)
                                    else {
                                        // There is broken release which has no release assets: https://github.com/jdx/mise/releases/tag/v2026.2.14
                                        return PathBuf::new();
                                    };
                                    let download_cache =
                                        download_cache_dir.join(format!("{version}-{f}"));
                                    let url = &asset.browser_download_url;
                                    eprint!("downloading {url} for signature verification ... ");
                                    if download_cache.is_file() {
                                        eprintln!("already downloaded");
                                    } else {
                                        download_to_buf(url, &mut buf);
                                        eprintln!("download complete");
                                        fs::write(&download_cache, &buf).unwrap();
                                        buf.clear();
                                    }
                                    download_cache
                                });
                            if checksum.as_os_str().is_empty() || sig.as_os_str().is_empty() {
                                continue;
                            }

                            let v = crates_io_info
                                .versions
                                .iter()
                                .find(|v| v.num == *semver_version)
                                .unwrap();
                            let url = format!("https://crates.io{}", v.dl_path);
                            let pubkey_download_cache =
                                &download_cache_dir.join(format!("{version}-minisign.pub"));
                            eprint!("downloading {url} for signature verification ... ");
                            if pubkey_download_cache.is_file() {
                                eprintln!("already downloaded");
                            } else {
                                download_to_buf(&url, &mut buf);
                                if sha256(&buf) != v.checksum {
                                    panic!("checksum mismatch for {url}");
                                }
                                let decoder = flate2::read::GzDecoder::new(&*buf);
                                let mut archive = tar::Archive::new(decoder);
                                for entry in archive.entries().unwrap() {
                                    let mut entry = entry.unwrap();
                                    let path = entry.path().unwrap();
                                    if path.file_name() == Some(OsStr::new("minisign.pub")) {
                                        entry.unpack(pubkey_download_cache).unwrap();
                                        break;
                                    }
                                }
                                buf.clear();
                                eprintln!("download complete");
                            }
                            let pubkey =
                                minisign_verify::PublicKey::from_file(pubkey_download_cache)
                                    .unwrap();
                            eprint!("verifying checksum file for {package}@{version} ... ");
                            let allow_legacy = false;
                            pubkey
                                .verify(
                                    &fs::read(&checksum).unwrap(),
                                    &minisign_verify::Signature::from_file(sig).unwrap(),
                                    allow_legacy,
                                )
                                .unwrap();
                            verified_checksum = Some(
                                fs::read_to_string(checksum)
                                    .unwrap()
                                    .lines()
                                    .filter_map(|l| l.split_once("  "))
                                    .map(|(h, f)| {
                                        (f.trim_ascii().to_owned(), h.trim_ascii().to_owned())
                                    })
                                    .collect(),
                            );
                            eprintln!("done");
                        }
                        "cosign" => {
                            let [Some(checksum), Some(bundle)] =
                                ["cosign_checksums.txt", "cosign_checksums.txt.sigstore.json"].map(
                                    |f| {
                                        let asset = release
                                            .assets
                                            .iter()
                                            .find(|asset| asset.name.ends_with(f))?;
                                        let download_cache =
                                            download_cache_dir.join(format!("{version}-{f}"));
                                        let url = &asset.browser_download_url;
                                        eprint!(
                                            "downloading {url} for signature verification ... "
                                        );
                                        if download_cache.is_file() {
                                            eprintln!("already downloaded");
                                        } else {
                                            download_to_buf(url, &mut buf);
                                            eprintln!("download complete");
                                            fs::write(&download_cache, &buf).unwrap();
                                            buf.clear();
                                        }
                                        Some(download_cache)
                                    },
                                )
                            else {
                                // Retry incomplete maintenance releases on the next update.
                                assert!(
                                    backfill,
                                    "missing verification files for {package}@{version}"
                                );
                                continue;
                            };
                            eprint!("verifying checksum file for {package}@{version} ... ");
                            cmd!(
                                "cosign",
                                "verify-blob",
                                &checksum,
                                "--bundle",
                                bundle,
                                "--certificate-identity",
                                "keyless@projectsigstore.iam.gserviceaccount.com",
                                "--certificate-oidc-issuer",
                                "https://accounts.google.com"
                            )
                            .run();
                            verified_checksum = Some(
                                fs::read_to_string(checksum)
                                    .unwrap()
                                    .lines()
                                    .filter_map(|l| l.split_once("  "))
                                    .map(|(h, f)| {
                                        (f.trim_ascii().to_owned(), h.trim_ascii().to_owned())
                                    })
                                    .collect(),
                            );
                            eprintln!("done");
                        }
                        "syft" => {
                            // Refs: https://oss.anchore.com/docs/installation/verification/
                            let mut checksum = None;
                            let mut bundle = None;
                            let mut certificate = None;
                            let mut signature = None;
                            for (f, out) in [
                                ("checksums.txt", &mut checksum),
                                /* >= 1.54.0 */ ("checksums.txt.sigstore.json", &mut bundle),
                                /* < 1.54.0 */ ("checksums.txt.pem", &mut certificate),
                                /* < 1.54.0 */ ("checksums.txt.sig", &mut signature),
                            ] {
                                let Some(asset) =
                                    release.assets.iter().find(|asset| asset.name.ends_with(f))
                                else {
                                    continue;
                                };
                                let download_cache =
                                    download_cache_dir.join(format!("{version}-{f}"));
                                let url = &asset.browser_download_url;
                                eprint!("downloading {url} for signature verification ... ");
                                if download_cache.is_file() {
                                    eprintln!("already downloaded");
                                } else {
                                    download_to_buf(url, &mut buf);
                                    eprintln!("download complete");
                                    fs::write(&download_cache, &buf).unwrap();
                                    buf.clear();
                                }
                                *out = Some(download_cache);
                            }
                            if backfill
                                && (checksum.is_none()
                                    || (bundle.is_none()
                                        && (certificate.is_none() || signature.is_none())))
                            {
                                continue;
                            }
                            let checksum = checksum.unwrap();
                            eprint!("verifying checksum file for {package}@{version} ... ");
                            if let Some(bundle) = bundle {
                                cmd!(
                                    "cosign",
                                    "verify-blob",
                                    &checksum,
                                    "--bundle",
                                    bundle,
                                    "--certificate-identity-regexp",
                                    format!("https://github\\.com/{repo}/\\.github/workflows/.+"),
                                    "--certificate-oidc-issuer",
                                    "https://token.actions.githubusercontent.com"
                                )
                                .run();
                            } else {
                                cmd!(
                                    "cosign",
                                    "verify-blob",
                                    &checksum,
                                    "--certificate",
                                    certificate.unwrap(),
                                    "--signature",
                                    signature.unwrap(),
                                    "--certificate-identity-regexp",
                                    format!("https://github\\.com/{repo}/\\.github/workflows/.+"),
                                    "--certificate-oidc-issuer",
                                    "https://token.actions.githubusercontent.com"
                                )
                                .run();
                            }
                            verified_checksum = Some(
                                fs::read_to_string(checksum)
                                    .unwrap()
                                    .lines()
                                    .filter_map(|l| l.split_once("  "))
                                    .map(|(h, f)| {
                                        (f.trim_ascii().to_owned(), h.trim_ascii().to_owned())
                                    })
                                    .collect(),
                            );
                            eprintln!("done");
                        }
                        _ => {}
                    }
                }
            }
            None => {
                if let Some(asset) = release.assets.iter().find(|asset| {
                    asset.name.contains(".asc")
                        || asset.name.contains(".gpg")
                        || asset.name.contains(".sig")
                        || asset.name.contains(".minisig")
                        || asset.name.contains(".pem")
                        || asset.name.contains(".crt")
                        || asset.name.contains(".key")
                        || asset.name.contains(".pub")
                }) {
                    eprintln!(
                        "{package} may support other signature verification methods using {}",
                        asset.name
                    );
                }
            }
        }

        let mut download_info = BTreeMap::new();
        let mut minisign_binstall_pubkey = None;
        for (&platform, base_download_info) in &base_info.platform {
            let asset_names = base_download_info
                .asset_name
                .as_ref()
                .or(base_info.asset_name.as_ref())
                .unwrap_or_else(|| panic!("asset_name is needed for {package} on {platform:?}"))
                .as_slice()
                .iter()
                .map(|asset_name| {
                    replace_vars(
                        asset_name,
                        package,
                        Some(version),
                        Some(platform),
                        base_info.rust_crate.as_deref(),
                    )
                })
                .collect::<Vec<_>>();
            let (url, digest, asset_name) = match asset_names.iter().find_map(|asset_name| {
                release
                    .assets
                    .iter()
                    .find(|asset| asset.name == *asset_name)
                    .map(|asset| (asset, asset_name))
            }) {
                Some((asset, asset_name)) => {
                    (asset.browser_download_url.clone(), &asset.digest, asset_name.clone())
                }
                None => {
                    eprintln!("no asset '{asset_names:?}' for host platform '{platform:?}'");
                    continue;
                }
            };

            eprint!("downloading {url} for etag and checksum ... ");
            let download_cache = &download_cache_dir.join(format!(
                "{version}-{platform:?}-{}",
                Path::new(&url).file_name().unwrap().to_str().unwrap()
            ));
            let response = download(&url);
            let etag = response
                .headers()
                .get("etag")
                .expect("binary should have an etag")
                .to_str()
                .unwrap()
                .replace('"', "");

            if let Some(ManifestRef::Real(ref manifest)) = existing_manifest {
                if let Some(entry) = manifest.download_info.get(&platform) {
                    if entry.etag == etag {
                        eprintln!("existing etag matched");
                        // NB: Comment out these two lines when adding verification for old release.
                        download_info.insert(platform, entry.clone());
                        continue;
                    }
                    eprintln!("warn: existing etag no longer valid.");
                } else {
                    eprintln!("existing manifest for {version} is missing platform {platform:?}");
                }
            }

            if download_cache.is_file() {
                eprintln!("already downloaded");
                fs::File::open(download_cache).unwrap().read_to_end(&mut buf).unwrap(); // Not buffered because it is read at once.
            } else {
                response.into_body().into_reader().read_to_end(&mut buf).unwrap();
                eprintln!("download complete");
                fs::write(download_cache, &buf).unwrap();
            }

            eprintln!("getting sha256 hash for {url}");
            let hash = sha256(&buf);
            if let Some(digest) = digest
                && hash != digest.strip_prefix("sha256:").unwrap()
            {
                panic!("digest mismatch between GitHub release page and actually downloaded file");
            }
            eprintln!("{hash} *{asset_name}");
            let bin_url = &url;

            if let Some(signing) = &base_info.signing {
                match &signing.kind {
                    _ if !signing_version_req.as_ref().unwrap().matches(semver_version) => {}
                    SigningKind::GhAttestation { signer_workflow } => {
                        eprintln!("verifying {url} with gh attestation verify");
                        let signer_workflow = signer_workflow.replace("${repo}", repo);
                        cmd!(
                            "gh",
                            "attestation",
                            "verify",
                            "--repo",
                            repo,
                            "--signer-workflow",
                            signer_workflow,
                            &download_cache
                        )
                        .run();
                    }
                    SigningKind::MinisignBinstall => {
                        let Some(crates_io_info) = &crates_io_info else {
                            panic!(
                                "signing kind minisign-binstall is supported only for rust crate"
                            );
                        };
                        let url = url.clone() + ".sig";
                        let sig_download_cache = &download_cache.with_added_extension("sig");
                        eprint!("downloading {url} for signature validation ... ");
                        let sig = if sig_download_cache.is_file() {
                            eprintln!("already downloaded");
                            minisign_verify::Signature::from_file(sig_download_cache).unwrap()
                        } else {
                            let buf = download(&url).body_mut().read_to_string().unwrap();
                            eprintln!("download complete");
                            fs::write(sig_download_cache, &buf).unwrap();
                            minisign_verify::Signature::decode(&buf).unwrap()
                        };

                        let v = crates_io_info
                            .versions
                            .iter()
                            .find(|v| v.num == *semver_version)
                            .unwrap();
                        let url = format!("https://crates.io{}", v.dl_path);
                        let crate_download_cache =
                            &download_cache_dir.join(format!("{version}-Cargo.toml"));
                        eprint!("downloading {url} for signature verification ... ");
                        if crate_download_cache.is_file() {
                            eprintln!("already downloaded");
                        } else {
                            download_to_buf(&url, &mut buf2);
                            if sha256(&buf2) != v.checksum {
                                panic!("checksum mismatch for {url}");
                            }
                            let decoder = flate2::read::GzDecoder::new(&*buf2);
                            let mut archive = tar::Archive::new(decoder);
                            for entry in archive.entries().unwrap() {
                                let mut entry = entry.unwrap();
                                let path = entry.path().unwrap();
                                if path.file_name() == Some(OsStr::new("Cargo.toml")) {
                                    entry.unpack(crate_download_cache).unwrap();
                                    break;
                                }
                            }
                            buf2.clear();
                            eprintln!("download complete");
                        }
                        if minisign_binstall_pubkey.is_none() {
                            let cargo_manifest = toml::de::from_str::<cargo_manifest::Manifest>(
                                &fs::read_to_string(crate_download_cache).unwrap(),
                            )
                            .unwrap();
                            eprintln!(
                                "algorithm: {}",
                                cargo_manifest.package.metadata.binstall.signing.algorithm
                            );
                            eprintln!(
                                "pubkey: {}",
                                cargo_manifest.package.metadata.binstall.signing.pubkey
                            );
                            assert_eq!(
                                cargo_manifest.package.metadata.binstall.signing.algorithm,
                                "minisign"
                            );
                            minisign_binstall_pubkey = Some(
                                minisign_verify::PublicKey::from_base64(
                                    &cargo_manifest.package.metadata.binstall.signing.pubkey,
                                )
                                .unwrap(),
                            );
                        }
                        let pubkey = minisign_binstall_pubkey.as_ref().unwrap();
                        eprint!("verifying signature for {bin_url} ... ");
                        let allow_legacy = false;
                        pubkey.verify(&buf, &sig, allow_legacy).unwrap();
                        eprintln!("done");
                    }
                    SigningKind::Custom => {
                        if let Some(verified_checksum) = &verified_checksum {
                            let asset_name_cwd = format!("./{asset_name}");
                            let mut checked = false;
                            for (f, h) in verified_checksum {
                                if *f == asset_name || *f == asset_name_cwd {
                                    checked = true;
                                    assert_eq!(
                                        hash, *h,
                                        "verified checksum doesn't match with sha256 hash of {asset_name} in {package}@{version}"
                                    );
                                }
                            }
                            assert!(
                                checked,
                                "{asset_name} not found in verified checksum for {package}@{version}"
                            );
                        } else {
                            unimplemented!(
                                "unimplemented tool-specific signing handling for {package}"
                            );
                        }
                    }
                }
            }

            download_info.insert(
                platform,
                ManifestDownloadInfo::new(
                    Some(url),
                    etag,
                    hash,
                    base_download_info.bin.as_ref().or(base_info.bin.as_ref()).map(|s| {
                        s.map(|s| {
                            replace_vars(
                                s,
                                package,
                                Some(version),
                                Some(platform),
                                base_info.rust_crate.as_deref(),
                            )
                        })
                    }),
                ),
            );
            buf.clear();
        }
        if download_info.is_empty() {
            eprintln!("no release asset for {package} {version}");
            continue;
        }
        // compact manifest
        // TODO: do this before download binaries
        if !base_info.prefer_linux_gnu {
            if download_info.contains_key(&HostPlatform::x86_64_linux_gnu)
                && download_info.contains_key(&HostPlatform::x86_64_linux_musl)
            {
                download_info.remove(&HostPlatform::x86_64_linux_gnu);
            }
            if download_info.contains_key(&HostPlatform::aarch64_linux_gnu)
                && download_info.contains_key(&HostPlatform::aarch64_linux_musl)
            {
                download_info.remove(&HostPlatform::aarch64_linux_gnu);
            }
            if download_info.contains_key(&HostPlatform::powerpc64le_linux_gnu)
                && download_info.contains_key(&HostPlatform::powerpc64le_linux_musl)
            {
                download_info.remove(&HostPlatform::powerpc64le_linux_gnu);
            }
            if download_info.contains_key(&HostPlatform::riscv64_linux_gnu)
                && download_info.contains_key(&HostPlatform::riscv64_linux_musl)
            {
                download_info.remove(&HostPlatform::riscv64_linux_gnu);
            }
            if download_info.contains_key(&HostPlatform::s390x_linux_gnu)
                && download_info.contains_key(&HostPlatform::s390x_linux_musl)
            {
                download_info.remove(&HostPlatform::s390x_linux_gnu);
            }
        }
        if download_info.contains_key(&HostPlatform::x86_64_macos)
            && download_info.contains_key(&HostPlatform::aarch64_macos)
            && download_info[&HostPlatform::x86_64_macos].url
                == download_info[&HostPlatform::aarch64_macos].url
        {
            // macOS universal binary or x86_64 binary that works on both x86_64 and AArch64 (rosetta).
            download_info.remove(&HostPlatform::aarch64_macos);
        }
        if download_info.contains_key(&HostPlatform::x86_64_windows)
            && download_info.contains_key(&HostPlatform::aarch64_windows)
            && download_info[&HostPlatform::x86_64_windows].url
                == download_info[&HostPlatform::aarch64_windows].url
        {
            // x86_64 Windows binary that works on both x86_64 and AArch64.
            download_info.remove(&HostPlatform::aarch64_windows);
        }
        has_build_metadata |= !semver_version.build.is_empty();
        if semver_version.pre.is_empty() {
            semver_versions.insert(semver_version.clone());
        }
        manifests.map.insert(reverse_semver, ManifestRef::Real(Manifest::new(download_info)));

        // update an existing manifests.json to avoid discarding work done in the event of a fetch error.
        if existing_manifest.is_some() && !version_req_given {
            write_manifests(manifest_path, &manifests.clone());
            eprintln!("wrote {} with incomplete data", manifest_path.display());
        }
    }
    if base_info.immediate_yank_reflection {
        let mut prev: Option<&Version> = None;
        for (Reverse(v), m) in manifests.map.iter_mut().rev() {
            let ManifestRef::Real(m) = m else { continue };
            if base_info.rust_crate.is_some() {
                m.previous_stable_version = prev.cloned();
            } else {
                m.previous_stable_version = None;
            }
            prev = Some(v);
        }
    }
    if has_build_metadata {
        eprintln!(
            "omitting patch/minor version is not supported yet for package with build metadata"
        );
    } else if !semver_versions.is_empty() {
        // Don't promote an ineligible backfill if all versions are still cooling down.
        let mut prev_version = if check_missing { None } else { semver_versions.first() };
        for version in &semver_versions {
            if releases[&Reverse(version.clone())].1.published_at > before {
                continue; // Exclude very recently released version from candidate for latest and omitted versions.
            }
            if let Some(crates_io_info) = &crates_io_info {
                if let Some(v) = crates_io_info.versions.iter().find(|v| v.num == *version) {
                    if v.yanked {
                        continue; // Exclude yanked version from candidate for latest and omitted versions.
                    }
                } else {
                    continue; // Exclude version not released on crates.io from candidate for latest and omitted versions.
                }
            }
            if base_info.broken.contains(version) {
                continue; // Exclude version marked as broken from candidate for latest and omitted versions.
            }
            if !(version.major == 0 && version.minor == 0) {
                manifests.map.insert(
                    Reverse(Version::omitted(version.major, Some(version.minor))),
                    ManifestRef::Ref { version: version.clone().into() },
                );
            }
            if version.major != 0 {
                manifests
                    .map
                    .insert(Reverse(Version::omitted(version.major, None)), ManifestRef::Ref {
                        version: version.clone().into(),
                    });
            }
            if !check_missing || version_req.matches(version) {
                prev_version = Some(version);
            }
        }
        if let Some(version) = prev_version {
            manifests.map.insert(Reverse(Version::latest()), ManifestRef::Ref {
                version: version.clone().into(),
            });
        }
    }

    let ManifestRef::Ref { version: latest_version } =
        manifests.map.get(&Reverse(Version::latest())).expect("no versions found").clone()
    else {
        unreachable!()
    };
    if latest_only {
        manifests.map.retain(|k, _| k.0 == Version::latest() || k.0 == latest_version);
    }
    let ManifestRef::Real(latest_manifest) = &manifests.map[&Reverse(latest_version.clone())]
    else {
        unreachable!()
    };
    for &p in base_info.platform.keys() {
        if !manifests
            .map
            .values()
            .any(|m| matches!(m, ManifestRef::Real(m) if m.download_info.contains_key(&p)))
        {
            panic!(
                "platform list in base manifest for {package} contains {p:?}, \
                 but result manifest doesn't contain it; \
                 consider removing {p:?} from platform list in base manifest"
            );
        }
        if latest_manifest.download_info.contains_key(&p) {
            continue;
        }
        if !base_info.prefer_linux_gnu {
            if p == HostPlatform::x86_64_linux_gnu
                && latest_manifest.download_info.contains_key(&HostPlatform::x86_64_linux_musl)
            {
                continue;
            }
            if p == HostPlatform::aarch64_linux_gnu
                && latest_manifest.download_info.contains_key(&HostPlatform::aarch64_linux_musl)
            {
                continue;
            }
            if p == HostPlatform::powerpc64le_linux_gnu
                && latest_manifest.download_info.contains_key(&HostPlatform::powerpc64le_linux_musl)
            {
                continue;
            }
            if p == HostPlatform::riscv64_linux_gnu
                && latest_manifest.download_info.contains_key(&HostPlatform::riscv64_linux_musl)
            {
                continue;
            }
            if p == HostPlatform::s390x_linux_gnu
                && latest_manifest.download_info.contains_key(&HostPlatform::s390x_linux_musl)
            {
                continue;
            }
        }
        if p == HostPlatform::x86_64_macos
            && latest_manifest.download_info.contains_key(&HostPlatform::aarch64_macos)
        {
            // The value of x86_64 macOS binaries has significantly decreased since GitHub Actions
            // deprecated macos-13 runner. While the recently introduced macos-15-intel is available
            // until 2027-08, people aren't paying much attention to it at this time.
            continue;
        }
        panic!(
            "platform list in base manifest for {package} contains {p:?}, \
             but latest release ({latest_version}) doesn't contain it; \
             consider marking {latest_version} as broken by adding 'broken' field to base manifest"
        );
    }

    let original_manifests = manifests.clone();
    let mut template = Some(ManifestTemplate::default());
    'outer: for (version, manifest) in &mut manifests.map {
        let ManifestRef::Real(manifest) = manifest else {
            continue;
        };
        let version = &*version.0.to_string();
        let t = template.as_mut().unwrap();
        #[allow(clippy::literal_string_with_formatting_args)]
        for (platform, d) in &mut manifest.download_info {
            let template_url = d.url.take().unwrap().replace(version, "${version}");
            let template_bin = d.bin.take().map(|s| s.map(|s| s.replace(version, "${version}")));
            if let Some(d) = t.download_info.get(platform) {
                if template_url != d.url || template_bin != d.bin {
                    template = None;
                    break 'outer;
                }
            } else {
                t.download_info.insert(
                    *platform,
                    ManifestTemplateDownloadInfo::new(template_url, template_bin),
                );
            }
        }
    }
    if template.is_none() {
        manifests = original_manifests;
    } else {
        manifests.template = template;
    }

    manifests.rust_crate = base_info.rust_crate;

    write_manifests(manifest_path, &manifests);
    eprintln!("wrote {}", manifest_path.display());
}

#[track_caller]
fn write_manifests(manifest_path: &Path, manifests: &Manifests) {
    let mut buf = serde_json::to_vec_pretty(&manifests).unwrap();
    buf.push(b'\n');
    fs::write(manifest_path, buf).unwrap();
}

#[allow(clippy::literal_string_with_formatting_args)]
#[track_caller]
fn replace_vars(
    s: &str,
    package: &str,
    version: Option<&str>,
    platform: Option<HostPlatform>,
    rust_crate: Option<&str>,
) -> String {
    static RUST_SPECIFIC: &[(&str, fn(HostPlatform) -> &'static str)] = &[
        ("${rust_target}", HostPlatform::rust_target),
        ("${rust_target_arch}", HostPlatform::rust_target_arch),
        ("${rust_target_os}", HostPlatform::rust_target_os),
    ];
    // zola is Rust crate, but is not released on crates.io.
    static KNOWN_RUST_CRATE_NOT_IN_CRATES_IO: &[&str] = &["zola"];
    let mut s = s.replace("${package}", package).replace("${tool}", package);
    if let Some(platform) = platform {
        s = s.replace("${exe}", platform.exe_suffix());
        if rust_crate.is_some() || KNOWN_RUST_CRATE_NOT_IN_CRATES_IO.contains(&package) {
            for &(var, f) in RUST_SPECIFIC {
                s = s.replace(var, f(platform));
            }
        }
    }
    if let Some(version) = version {
        s = s.replace("${version}", version);
    }
    if s.contains('$') {
        for &(var, _) in RUST_SPECIFIC {
            if s.contains(var) {
                panic!(
                    "base manifest for {package} refers {var}, but 'rust_crate' field is not set"
                );
            }
        }
        panic!("variable not fully replaced: '{s}'");
    }
    s
}

fn sha256(buf: &[u8]) -> String {
    let hash = digest::digest(&digest::SHA256, buf);
    let mut hex = String::with_capacity(hash.as_ref().len() * 2);
    for byte in hash.as_ref() {
        write!(hex, "{byte:02x}").unwrap();
    }
    hex
}

struct GitHubTokens {
    // In my experience, only api.github.com have severe rate limit.
    // https://api.github.com/
    // Refs: https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api
    api: RwLock<Option<String>>,
    // https://raw.githubusercontent.com/
    // Refs: https://stackoverflow.com/questions/66522261/does-github-rate-limit-access-to-public-raw-files
    raw: RwLock<Option<String>>,
    // https://github.com/*/*/releases/download/
    other: RwLock<Option<String>>,
}
const GITHUB_START: &str = "https://github.com/";
const GITHUB_API_START: &str = "https://api.github.com/";
const GITHUB_RAW_START: &str = "https://raw.githubusercontent.com/";
impl GitHubTokens {
    fn get(&self, url: &str) -> Option<String> {
        if url.starts_with(GITHUB_RAW_START) {
            self.raw.read().unwrap().clone()
        } else if url.starts_with(GITHUB_API_START) {
            self.api.read().unwrap().clone()
        } else if url.starts_with(GITHUB_START) {
            self.other.read().unwrap().clone()
        } else {
            None
        }
    }
    fn clear(&self, url: &str) {
        if url.starts_with(GITHUB_RAW_START) {
            *self.raw.write().unwrap() = None;
        } else if url.starts_with(GITHUB_API_START) {
            *self.api.write().unwrap() = None;
        } else if url.starts_with(GITHUB_START) {
            *self.other.write().unwrap() = None;
        }
    }
}
static GITHUB_TOKENS: LazyLock<GitHubTokens> = LazyLock::new(|| {
    let token = env::var("GITHUB_TOKEN").ok().filter(|v| !v.is_empty());
    GitHubTokens {
        raw: RwLock::new(token.clone()),
        api: RwLock::new(token.clone()),
        other: RwLock::new(token),
    }
});

#[track_caller]
fn download(url: &str) -> ureq::http::Response<ureq::Body> {
    static AGENT: LazyLock<ureq::Agent> = LazyLock::new(|| {
        ureq::Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(30)))
            .max_redirects(5)
            .build()
            .new_agent()
    });

    let mut token = GITHUB_TOKENS.get(url);
    let mut retry = 0;
    let mut retry_time = 0;
    let mut max_retry = 6;
    let is_github_api = url.starts_with(GITHUB_API_START);
    if token.is_none() {
        max_retry /= 2;
    }
    let mut last_error;
    loop {
        let mut req = AGENT.get(url);
        if let Some(token) = &token {
            req = req.header("Authorization", format!("Bearer {token}"));
        }
        if is_github_api {
            req = req
                .header("Accept", "application/vnd.github+json")
                .header("X-GitHub-Api-Version", "2022-11-28");
        }
        match req.call() {
            Ok(res) => return res,
            Err(e) => last_error = Some(e),
        }
        retry_time += 1;
        if token.is_some() && retry == max_retry / 2 {
            retry_time = 0;
            token = None;
            // rate limit
            GITHUB_TOKENS.clear(url);
        }
        retry += 1;
        if retry > max_retry {
            break;
        }
        eprintln!("download failed; retrying after {}s ({retry}/{max_retry})", retry_time * 2);
        std::thread::sleep(Duration::from_secs(retry_time * 2));
    }
    panic!("{}", last_error.unwrap())
}

#[track_caller]
fn download_to_buf(url: &str, buf: &mut Vec<u8>) {
    download(url).into_body().into_reader().read_to_end(buf).unwrap();
}

#[track_caller]
fn download_json<T: DeserializeOwned>(url: &str) -> T {
    // GitHub release lists can exceed the 10 MiB limit of Body::read_json.
    let reader = BufReader::new(download(url).into_body().into_reader());
    serde_json::from_reader(reader).unwrap()
}

#[allow(dead_code)]
#[must_use]
fn create_github_raw_link(repository: &str, branch: &str, filename: &str) -> String {
    format!("{GITHUB_RAW_START}{repository}/{branch}/{filename}")
}

mod github {
    use serde_derive::Deserialize;

    // https://api.github.com/repos/<repo>/releases
    pub(crate) type Releases = Vec<Release>;

    // https://api.github.com/repos/<repo>/releases/<tag>
    #[derive(Debug, Deserialize)]
    pub(crate) struct Release {
        pub(crate) tag_name: String,
        pub(crate) prerelease: bool,
        pub(crate) published_at: jiff::Timestamp,
        pub(crate) assets: Vec<ReleaseAsset>,
    }

    #[derive(Debug, Deserialize)]
    pub(crate) struct ReleaseAsset {
        pub(crate) name: String,
        // pub(crate) content_type: String,
        // Note that this field is null if the release is old.
        pub(crate) digest: Option<String>,
        pub(crate) browser_download_url: String,
    }
}

mod crates_io {
    use serde_derive::Deserialize;

    // https://crates.io/api/v1/crates/<crate>
    #[derive(Debug, Deserialize)]
    pub(crate) struct Crate {
        pub(crate) versions: Vec<Version>,
        #[serde(rename = "crate")]
        pub(crate) crate_: CrateMetadata,
    }

    #[derive(Debug, Deserialize)]
    pub(crate) struct Version {
        pub(crate) checksum: String,
        pub(crate) dl_path: String,
        pub(crate) num: semver::Version,
        pub(crate) yanked: bool,
    }

    #[derive(Debug, Deserialize)]
    pub(crate) struct CrateMetadata {
        #[allow(dead_code)]
        pub(crate) homepage: Option<String>,
        pub(crate) repository: Option<String>,
    }
}

mod cargo_manifest {
    use serde_derive::Deserialize;

    #[derive(Debug, Deserialize)]
    pub(crate) struct Manifest {
        pub(crate) package: Package,
    }

    #[derive(Debug, Deserialize)]
    pub(crate) struct Package {
        pub(crate) metadata: Metadata,
    }

    #[derive(Debug, Deserialize)]
    pub(crate) struct Metadata {
        pub(crate) binstall: Binstall,
    }

    #[derive(Debug, Deserialize)]
    pub(crate) struct Binstall {
        pub(crate) signing: BinstallSigning,
    }

    #[derive(Debug, Deserialize)]
    pub(crate) struct BinstallSigning {
        pub(crate) algorithm: String,
        pub(crate) pubkey: String,
    }
}
