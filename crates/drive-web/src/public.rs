//! Shared allowlist for the embedded application and the external web directory.
//! Nothing in a data directory, source map or unknown extension is a web asset.
use std::fs;
use std::io;
use std::path::Path;

pub fn mime(path: &Path) -> Option<&'static str> {
    Some(match path.extension()?.to_str()? {
        "js" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "wasm" => "application/wasm",
        "woff2" => "font/woff2",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "webp" => "image/webp",
        "jpg" | "jpeg" => "image/jpeg",
        _ => return None,
    })
}

/// Return only relative public paths. Never follow a symlink into private storage.
pub fn files(root: &Path) -> io::Result<Vec<String>> {
    let assets = root.join("assets");
    if !root.join("index.html").symlink_metadata()?.is_file()
        || !assets.symlink_metadata()?.is_dir()
    {
        return Err(io::Error::other(
            "expected a regular index.html and assets directory",
        ));
    }
    let mut paths = vec!["index.html".to_string()];
    // The media fetch worker must be served at the Drive origin root.
    // Keep the exact name allowlisted and reject links just like index.html.
    match root.join("drive-media.js").symlink_metadata() {
        Ok(meta) if meta.is_file() => paths.push("drive-media.js".into()),
        Ok(_) => return Err(io::Error::other("expected a regular media worker")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    for entry in fs::read_dir(&assets)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() || mime(&entry.path()).is_none() {
            continue;
        }
        let file = entry
            .file_name()
            .into_string()
            .map_err(|_| io::Error::other("non-UTF-8 asset name"))?;
        if !file
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            return Err(io::Error::other("invalid asset name"));
        }
        paths.push(format!("assets/{file}"));
        for ext in ["br", "gz"] {
            let variant = format!("assets/{file}.{ext}");
            match root.join(&variant).symlink_metadata() {
                Ok(meta) if meta.is_file() => paths.push(variant),
                Ok(_) => (),
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e),
            }
        }
    }
    paths.sort_unstable();
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_files_exclude_unrecognized_and_orphan_variants() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let assets = root.join("assets");
        fs::create_dir(&assets).unwrap();
        fs::write(root.join("index.html"), b"html").unwrap();
        for name in [
            "app.js",
            "app.js.br",
            "app.js.gz",
            "app.js.map",
            "extra.js.br",
            "drive.sqlite3",
            "drive.sqlite3.gz",
        ] {
            fs::write(assets.join(name), b"file").unwrap();
        }
        assert_eq!(
            files(root).unwrap(),
            [
                "assets/app.js",
                "assets/app.js.br",
                "assets/app.js.gz",
                "index.html"
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn neither_a_symlink_nor_its_variants_are_web_assets() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let assets = root.join("assets");
        fs::create_dir(&assets).unwrap();
        fs::write(root.join("index.html"), b"html").unwrap();
        fs::write(root.join("private"), b"private").unwrap();
        fs::write(assets.join("check.js"), b"check()").unwrap();
        symlink("../private", assets.join("check.js.gz")).unwrap();
        symlink("../private", assets.join("other.js")).unwrap();
        fs::write(assets.join("other.js.br"), b"other").unwrap();
        assert_eq!(files(root).unwrap(), ["assets/check.js", "index.html"]);
        symlink("private", root.join("drive-media.js")).unwrap();
        assert!(files(root).is_err());
        fs::remove_file(root.join("drive-media.js")).unwrap();
        fs::rename(&assets, root.join("elsewhere")).unwrap();
        symlink("elsewhere", &assets).unwrap();
        assert!(files(root).is_err());
    }
}
