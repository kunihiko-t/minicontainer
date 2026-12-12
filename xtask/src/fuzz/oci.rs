//! OCI Image Layoutのimport経路をメモリ上のlayoutで実行するfuzz入力。
//!
//! 入力は`oci-layout`、`index.json`、manifest、config、layerの五つの文書を、
//! この順にNUL byteで区切った列である。JSON文書は生のNULを含められないため、
//! 区切りが文書の中身と衝突しない。layerはbinaryなので、四つ目の区切りより
//! 後ろはNULも含めてすべてlayerとする。区切りが足りなければ、欠けた文書の
//! fileはlayoutに存在しない。
//!
//! sizeとdigestは変異でほぼ必ず食い違い、importはそこで止まる。そこで文書中の
//! `@LAYER_SIZE@`や`@LAYER_DIGEST@`のようなplaceholderを、harnessがbyte列から
//! 計算した値へ置き換えてから渡す。layer、config、manifestの順に値を決めるため、
//! どの文書を変異させても参照は整合し、変異はJSONの解析、意味の検証、configと
//! bundleの照合まで届く。blobは実際のdigestのpathへ置くので、中身が宣言と
//! 食い違う改ざんはこの形式では表せない。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use minicontainer_bundle::{ImageSpec, format_digest};
use minicontainer_oci::{
    ARCHITECTURE, MEDIA_TYPE_CONFIG, MEDIA_TYPE_INDEX, MEDIA_TYPE_LAYER, MEDIA_TYPE_MANIFEST, OS,
    OciError,
};
use sha2::{Digest, Sha256};

/// 文書の区切り。
const SEPARATOR: u8 = 0;

/// `oci-layout`の正準形。
const LAYOUT: &str = "{\"imageLayoutVersion\":\"1.0.0\"}";

/// 一つの入力をlayoutへ組み立ててimportする。成功したimportは、layerの
/// byte列をそのまま返し、そのbyte列はMiniBundleとしてparseできなければならない。
pub(super) fn execute(bytes: &[u8]) {
    let layout = MemoryLayout::from_input(bytes);
    let imported =
        minicontainer_oci::import_bundle_with(Path::new("fuzz-layout"), |relative, _| {
            layout.read(relative)
        });
    if let Ok(bundle) = imported {
        assert!(
            layout.layer.as_deref() == Some(bundle.as_slice()),
            "import must return the layer bytes unchanged"
        );
        assert!(
            minicontainer_bundle::parse(&bundle).is_ok(),
            "imported bytes must parse as a MiniBundle"
        );
    }
}

/// 組み込みseedのbundleの`(name, args, elf)`。
const SEEDS: [(&str, &[&str], &[u8]); 2] = [
    ("fuzz", &[], b"fuzz-elf"),
    ("fuzz-args", &["first", "second"], &[0xFF; 64]),
];

/// importが成功するlayoutを、placeholder付きの入力として返す。
pub(super) fn builtin_seeds() -> Vec<Vec<u8>> {
    SEEDS
        .iter()
        .map(|&(name, args, elf)| seed(name, args, elf))
        .collect()
}

/// exportと同じ文書列をplaceholder付きで組み立てる。nameとargsはJSONの
/// escapeが要らない文字だけを使う。
fn seed(name: &str, args: &[&str], elf: &[u8]) -> Vec<u8> {
    let layer = minicontainer_bundle::build(ImageSpec { name, args, elf })
        .expect("static oci seed must build");
    let cmd = args
        .iter()
        .map(|argument| format!("\"{argument}\""))
        .collect::<Vec<_>>()
        .join(",");
    let config = format!(
        "{{\"architecture\":\"{ARCHITECTURE}\",\"os\":\"{OS}\",\"config\":{{\"Entrypoint\":[\"{name}\"],\"Cmd\":[{cmd}]}},\"rootfs\":{{\"type\":\"layers\",\"diff_ids\":[\"@LAYER_DIGEST@\"]}}}}"
    );
    let manifest = format!(
        "{{\"schemaVersion\":2,\"mediaType\":\"{MEDIA_TYPE_MANIFEST}\",\"config\":{{\"mediaType\":\"{MEDIA_TYPE_CONFIG}\",\"size\":@CONFIG_SIZE@,\"digest\":\"@CONFIG_DIGEST@\"}},\"layers\":[{{\"mediaType\":\"{MEDIA_TYPE_LAYER}\",\"size\":@LAYER_SIZE@,\"digest\":\"@LAYER_DIGEST@\"}}]}}"
    );
    let index = format!(
        "{{\"schemaVersion\":2,\"mediaType\":\"{MEDIA_TYPE_INDEX}\",\"manifests\":[{{\"mediaType\":\"{MEDIA_TYPE_MANIFEST}\",\"size\":@MANIFEST_SIZE@,\"digest\":\"@MANIFEST_DIGEST@\",\"platform\":{{\"architecture\":\"{ARCHITECTURE}\",\"os\":\"{OS}\"}}}}]}}"
    );
    [
        LAYOUT.as_bytes(),
        index.as_bytes(),
        manifest.as_bytes(),
        config.as_bytes(),
        &layer,
    ]
    .join(&SEPARATOR)
}

/// 入力から組み立てたlayoutのfile。
struct MemoryLayout {
    /// layout rootからの相対pathとその中身。
    files: BTreeMap<PathBuf, Vec<u8>>,
    /// layerの文書。importが成功した時の返り値と比べる。
    layer: Option<Vec<u8>>,
}

impl MemoryLayout {
    /// 入力を文書へ分け、placeholderを解決してfileを並べる。
    fn from_input(bytes: &[u8]) -> Self {
        let mut documents = bytes.splitn(5, |byte| *byte == SEPARATOR);
        let layout = documents.next().unwrap_or_default();
        let index = documents.next();
        let manifest = documents.next();
        let config = documents.next();
        let layer = documents.next();

        let mut files = BTreeMap::new();
        let mut values = Vec::new();
        if let Some(layer) = layer {
            add_blob(&mut files, &mut values, "LAYER", layer.to_vec());
        }
        if let Some(config) = config {
            let config = patch(config, &values);
            add_blob(&mut files, &mut values, "CONFIG", config);
        }
        if let Some(manifest) = manifest {
            let manifest = patch(manifest, &values);
            add_blob(&mut files, &mut values, "MANIFEST", manifest);
        }
        if let Some(index) = index {
            files.insert(PathBuf::from("index.json"), patch(index, &values));
        }
        files.insert(PathBuf::from("oci-layout"), patch(layout, &values));
        Self {
            files,
            layer: layer.map(<[u8]>::to_vec),
        }
    }

    /// 一つのfileを返す。上限の検査はimport側に任せ、その検査も変異にさらす。
    fn read(&self, relative: &Path) -> Result<Vec<u8>, OciError> {
        self.files
            .get(relative)
            .cloned()
            .ok_or_else(|| OciError::Layout {
                path: relative.to_owned(),
                message: "file is absent from the fuzz layout".to_owned(),
            })
    }
}

/// blobをdigestのpathへ置き、それを指すplaceholderの値を足す。
fn add_blob(
    files: &mut BTreeMap<PathBuf, Vec<u8>>,
    values: &mut Vec<(String, String)>,
    role: &str,
    blob: Vec<u8>,
) {
    let hex = format_digest(Sha256::digest(&blob).into());
    values.push((format!("@{role}_SIZE@"), blob.len().to_string()));
    values.push((format!("@{role}_DIGEST@"), format!("sha256:{hex}")));
    files.insert(PathBuf::from(format!("blobs/sha256/{hex}")), blob);
}

/// 文書中の全placeholderを値へ置き換える。
fn patch(document: &[u8], values: &[(String, String)]) -> Vec<u8> {
    let mut patched = document.to_vec();
    for (token, value) in values {
        patched = replace_all(&patched, token.as_bytes(), value.as_bytes());
    }
    patched
}

/// `token`の出現をすべて`value`へ置き換える。
fn replace_all(text: &[u8], token: &[u8], value: &[u8]) -> Vec<u8> {
    let mut replaced = Vec::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.windows(token.len()).position(|window| window == token) {
        replaced.extend_from_slice(&rest[..at]);
        replaced.extend_from_slice(value);
        rest = &rest[at + token.len()..];
    }
    replaced.extend_from_slice(rest);
    replaced
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn documents_split_at_the_first_four_separators() {
        let layout = MemoryLayout::from_input(b"layout\0index\0manifest\0config\0la\0yer");

        assert_eq!(layout.layer.as_deref(), Some(&b"la\0yer"[..]));
        let read = |relative: &str| layout.read(Path::new(relative)).expect("present");
        assert_eq!(read("oci-layout"), b"layout");
        assert_eq!(read("index.json"), b"index");
        let blobs: Vec<&Vec<u8>> = layout
            .files
            .iter()
            .filter(|(path, _)| path.starts_with("blobs/sha256"))
            .map(|(_, bytes)| bytes)
            .collect();
        assert_eq!(blobs.len(), 3);
        for document in [&b"manifest"[..], b"config", b"la\0yer"] {
            assert!(blobs.iter().any(|blob| blob.as_slice() == document));
        }
    }

    #[test]
    fn missing_documents_are_absent_files() {
        let layout = MemoryLayout::from_input(b"only-layout\0only-index");

        assert_eq!(layout.layer, None);
        assert_eq!(
            layout.files.keys().collect::<Vec<_>>(),
            [Path::new("index.json"), Path::new("oci-layout")]
        );
        assert!(matches!(
            layout.read(Path::new("blobs/sha256/00")),
            Err(OciError::Layout { .. })
        ));
        let empty = MemoryLayout::from_input(b"");
        assert_eq!(
            empty.files.keys().collect::<Vec<_>>(),
            [Path::new("oci-layout")]
        );
    }

    #[test]
    fn placeholders_resolve_from_the_layer_up() {
        let input = b"@MANIFEST_SIZE@\0@MANIFEST_DIGEST@ @CONFIG_SIZE@\0@CONFIG_DIGEST@\0@LAYER_DIGEST@ @LAYER_SIZE@\0abc";
        let layout = MemoryLayout::from_input(input);

        let digest =
            |bytes: &[u8]| format!("sha256:{}", format_digest(Sha256::digest(bytes).into()));
        let config = format!("{} 3", digest(b"abc"));
        let manifest = digest(config.as_bytes());
        let index = format!("{} {}", digest(manifest.as_bytes()), config.len());
        let read = |relative: &str| layout.read(Path::new(relative)).expect("present");
        assert_eq!(read("index.json"), index.as_bytes());
        assert_eq!(read("oci-layout"), manifest.len().to_string().as_bytes());
        let blob = |document: &str| {
            let hex = &digest(document.as_bytes())["sha256:".len()..];
            read(&format!("blobs/sha256/{hex}"))
        };
        assert_eq!(blob(&config), config.as_bytes());
        assert_eq!(blob(&manifest), manifest.as_bytes());
    }

    #[test]
    fn replace_all_handles_adjacent_and_partial_tokens() {
        assert_eq!(replace_all(b"@A@@A@", b"@A@", b"x"), b"xx");
        assert_eq!(replace_all(b"@A @A@", b"@A@", b"x"), b"@A x");
        assert_eq!(replace_all(b"", b"@A@", b"x"), b"");
    }

    #[test]
    fn seeds_resolve_to_the_files_export_writes() {
        // zipは短い方で止まるため、seedが一つも作られなくても下の比較は通ってしまう。
        assert_eq!(builtin_seeds().len(), SEEDS.len());
        for ((name, args, elf), seed) in SEEDS.into_iter().zip(builtin_seeds()) {
            let bundle = minicontainer_bundle::build(ImageSpec { name, args, elf })
                .expect("seed bundle builds");
            let dest = std::env::temp_dir().join(format!(
                "minicontainer-fuzz-oci-{}-{name}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dest);
            minicontainer_oci::export_bundle(&bundle, &dest).expect("export seed bundle");
            let mut exported = BTreeMap::new();
            collect_files(&dest, &dest, &mut exported);
            fs::remove_dir_all(&dest).expect("cleanup");

            assert_eq!(MemoryLayout::from_input(&seed).files, exported, "{name}");
        }
    }

    #[test]
    fn seeds_import_to_their_layer() {
        for seed in builtin_seeds() {
            let layout = MemoryLayout::from_input(&seed);
            let imported =
                minicontainer_oci::import_bundle_with(Path::new("seed"), |relative, _| {
                    layout.read(relative)
                });

            assert_eq!(imported.as_ref().ok(), layout.layer.as_ref());
        }
    }

    /// corpusの`valid-`で始まるfileはimportが成功し、ほかは型付きerrorで止まる。
    /// 変異の起点として、成功する形と各検証で止まる形の両方を置いている。
    #[test]
    fn corpus_files_import_only_when_named_valid() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("corpus/oci");
        let mut checked = Vec::new();
        for entry in fs::read_dir(&dir).expect("oci corpus must exist") {
            let path = entry.expect("list oci corpus").path();
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .expect("UTF-8 corpus name")
                .to_owned();
            let layout = MemoryLayout::from_input(&fs::read(&path).expect("read corpus file"));
            let imported =
                minicontainer_oci::import_bundle_with(Path::new("corpus"), |relative, _| {
                    layout.read(relative)
                });
            match imported {
                Ok(bundle) => {
                    assert!(name.starts_with("valid-"), "{name} must not import");
                    assert_eq!(Some(&bundle), layout.layer.as_ref(), "{name}");
                }
                Err(error) => assert!(!name.starts_with("valid-"), "{name}: {error}"),
            }
            checked.push(name);
        }
        checked.sort();
        assert_eq!(
            checked,
            [
                "duplicate-key.bin",
                "empty.bin",
                "truncated.bin",
                "two-layers.bin",
                "valid-escaped-args.bin",
                "valid-golden.bin",
                "valid-literal-digests.bin",
                "valid-nesting-limit.bin",
                "valid-tool-variants.bin",
                "valid-unicode-escapes.bin",
            ]
        );
    }

    /// `root`以下の通常fileを、rootからの相対pathで集める。
    fn collect_files(root: &Path, dir: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(dir).expect("list exported layout") {
            let path = entry.expect("list exported layout").path();
            if path.is_dir() {
                collect_files(root, &path, files);
            } else {
                let relative = path.strip_prefix(root).expect("under root").to_owned();
                files.insert(relative, fs::read(&path).expect("read exported file"));
            }
        }
    }
}
