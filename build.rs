use flate2::write::GzEncoder;
use flate2::Compression;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) {
    println!("cargo:rerun-if-changed={}", dir.display());
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .expect("read static dir")
        .map(|e| e.expect("dir entry").path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_files(&path, out);
        } else if path.is_file() {
            println!("cargo:rerun-if-changed={}", path.display());
            out.push(path);
        }
    }
}

fn pack_static_assets() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let static_dir = manifest_dir.join("static");
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let blobs_dir = out_dir.join("static_blobs");
    fs::create_dir_all(&blobs_dir).expect("create static_blobs dir");

    let mut files = Vec::new();
    println!("cargo:rerun-if-changed={}", static_dir.display());
    if static_dir.is_dir() {
        collect_files(&static_dir, &mut files);
    }
    let mut entries: Vec<(String, PathBuf)> = files
        .into_iter()
        .map(|file| {
            let rel = file
                .strip_prefix(&static_dir)
                .expect("strip static prefix")
                .to_string_lossy()
                .replace('\\', "/");
            (rel, file)
        })
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let mut code = String::from(
        "struct StaticAsset {\n\
            path: &'static str,\n\
            bytes: &'static [u8],\n\
            gzipped: bool,\n\
        }\n\n\
        const STATIC_ASSETS: &[StaticAsset] = &[\n",
    );

    for (idx, (rel, file)) in entries.iter().enumerate() {
        let raw = fs::read(file).expect("read static asset");
        let (blob, gzipped) = if rel == "index.html" {
            (raw, false)
        } else {
            let mut enc = GzEncoder::new(Vec::new(), Compression::best());
            enc.write_all(&raw).expect("gzip static asset");
            let gz = enc.finish().expect("finish gzip");
            if gz.len() + 64 < raw.len() {
                (gz, true)
            } else {
                (raw, false)
            }
        };
        let blob_path = blobs_dir.join(format!("{idx}.bin"));
        fs::write(&blob_path, &blob).expect("write packed static blob");
        code.push_str(&format!(
            "    StaticAsset {{ path: {rel:?}, bytes: include_bytes!({:?}), gzipped: {gzipped} }},\n",
            blob_path.to_string_lossy()
        ));
    }
    code.push_str("];\n");
    fs::write(out_dir.join("static_assets.rs"), code).expect("write static_assets.rs");
}

fn main() {
    println!("cargo:rerun-if-changed=assets/kirolb.ico");
    pack_static_assets();
    let target = std::env::var("TARGET").expect("TARGET not set by Cargo");
    println!("cargo:rustc-env=KIROLB_BUILD_TARGET={target}");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/kirolb.ico");
        res.set("ProductName", "KiroLB");
        res.set("FileDescription", "KiroLB gateway");
        if let Err(e) = res.compile() {
            println!("cargo:warning=icon not embedded: {e}");
        }
    }
}
