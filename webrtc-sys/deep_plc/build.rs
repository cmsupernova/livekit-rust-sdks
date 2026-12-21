// Compile a private decoder. Never change which Opus WebRTC links against.
use std::{env, fs, io::Read, path::PathBuf, time::Duration};

use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};

const URL: &str = "https://downloads.xiph.org/releases/opus/opus-1.6.1.tar.gz";
const SHA256: &str = "6ffcb593207be92584df15b32466ed64bbec99109f007c82205f0194572411a1";

pub fn compile() -> PathBuf {
    println!("cargo:rerun-if-env-changed=LK_OPUS_ARCHIVE");
    println!("cargo:rerun-if-changed=deep_plc");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let cached = out.join("opus-1.6.1.tar.gz");
    let bytes = if let Some(path) = env::var_os("LK_OPUS_ARCHIVE") {
        let path = PathBuf::from(path);
        println!("cargo:rerun-if-changed={}", path.display());
        fs::read(path).expect("read LK_OPUS_ARCHIVE")
    } else if cached.is_file() {
        fs::read(&cached).expect("read cached Opus")
    } else {
        let mut bytes = Vec::new();
        reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(120))
            .build()
            .unwrap()
            .get(URL)
            .send()
            .and_then(|r| r.error_for_status())
            .expect("fetch Opus 1.6.1 or set LK_OPUS_ARCHIVE to the release tar.gz")
            .take(32 * 1024 * 1024)
            .read_to_end(&mut bytes)
            .expect("read Opus release");
        bytes
    };
    assert_eq!(format!("{:x}", Sha256::digest(&bytes)), SHA256, "Opus archive checksum");
    if !cached.is_file() {
        fs::write(cached, &bytes).expect("cache verified Opus");
    }
    let src = out.join("opus-1.6.1");
    let mut cc = cc::Build::new();
    let files = include_str!("decoder_sources.txt").lines().collect::<Vec<_>>();
    for entry in tar::Archive::new(GzDecoder::new(&bytes[..])).entries().unwrap() {
        let mut entry = entry.unwrap();
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let name = entry.path().unwrap();
        let Some(name) = name.strip_prefix("opus-1.6.1").ok().and_then(|p| p.to_str()) else {
            continue;
        };
        if name.ends_with(".h") || files.contains(&name) {
            entry.unpack_in(&out).expect("unpack Opus decoder");
        }
    }
    cc.include(&src);
    for dir in ["include", "celt", "silk", "silk/float", "dnn"] {
        cc.include(src.join(dir));
    }
    cc.include(".")
        .files(files.iter().map(|file| src.join(file)))
        .define("OPUS_BUILD", None)
        .define("ENABLE_DEEP_PLC", None)
        .define("ENABLE_HARDENING", None)
        .define("DISABLE_DEBUG_FLOAT", None)
        .warnings(false)
        .opt_level(2);
    if cc.get_compiler().is_like_msvc() {
        cc.flag("/FIdeep_plc/prefix.h").define("USE_ALLOCA", None);
        if env::var("CARGO_CFG_TARGET_ARCH").unwrap() == "x86_64" {
            cc.define("__SSE2__", None);
        }
    } else {
        cc.flag("-include").flag("deep_plc/prefix.h").define("VAR_ARRAYS", None);
    }
    cc.compile("lk_deep_plc");
    src.join("include")
}
