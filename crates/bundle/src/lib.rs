//! MiniBundleの構築と検証の境界。

#![forbid(unsafe_code)]

mod error;
mod manifest;
mod store;

use minios_abi::{
    boot::{BOOT_HEADER_LEN, BUNDLE_MAX_LEN, BootHeader, ByteRange},
    manifest::Manifest,
};
use sha2::{Digest, Sha256};

pub use error::{BundleError, StoreError};
pub use store::{Store, TagRecord};

/// MiniBundle全体の公開上限。pin留めABIのboot windowと同一である。
pub const MAX_BUNDLE_LEN: u64 = BUNDLE_MAX_LEN;

/// digestをstore pathやtag、CLI表示で共有する小文字hex64桁へ変換する。
pub fn format_digest(digest: [u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(64);
    for byte in digest {
        encoded.push(char::from(HEX[usize::from(byte >> 4)]));
        encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    encoded
}

/// 正規形MiniBundleを構築するimageの入力。
pub struct ImageSpec<'a> {
    pub name: &'a str,
    pub args: &'a [&'a str],
    pub elf: &'a [u8],
}

/// 入力bytesからmanifestとELFを借用する検証済みMiniBundle。
pub struct Bundle<'a> {
    pub header: BootHeader,
    pub manifest: Manifest<'a>,
    pub elf: &'a [u8],
}

/// 単一imageからmanifest v1の正規形MiniBundleを構築する。
pub fn build(spec: ImageSpec<'_>) -> Result<Vec<u8>, BundleError> {
    let manifest = manifest::encode_manifest(&spec)?;
    assemble(&manifest, spec.elf.len(), std::iter::once(spec.elf))
}

/// 正規形MiniBundleでのmanifest終端、ELF領域の開始位置、全体の長さ。
struct Layout {
    manifest_end: usize,
    elf_offset: usize,
    total_len: u64,
}

/// manifestとELF領域の長さから正規形の配置を求める。ELF領域はmanifestの後を
/// 0で埋めて8 byte境界から始まる。全体が[`BUNDLE_MAX_LEN`]を超えれば`TooLarge`を返す。
/// builderは可変長領域を確保する前の検査と実際の配置の両方にこれを使う。
fn layout(manifest_len: usize, elf_len: usize) -> Result<Layout, BundleError> {
    let manifest_end = BOOT_HEADER_LEN
        .checked_add(manifest_len)
        .ok_or(BundleError::LengthOverflow)?;
    let padding_len = (8 - manifest_end % 8) % 8;
    let elf_offset = manifest_end
        .checked_add(padding_len)
        .ok_or(BundleError::LengthOverflow)?;
    let total_len = elf_offset
        .checked_add(elf_len)
        .ok_or(BundleError::LengthOverflow)?;
    let total_len = u64::try_from(total_len).map_err(|_| BundleError::LengthOverflow)?;
    if total_len > BUNDLE_MAX_LEN {
        return Err(BundleError::TooLarge);
    }
    Ok(Layout {
        manifest_end,
        elf_offset,
        total_len,
    })
}

fn assemble<'a>(
    manifest: &[u8],
    elf_len: usize,
    elfs: impl Iterator<Item = &'a [u8]>,
) -> Result<Vec<u8>, BundleError> {
    let Layout {
        manifest_end,
        elf_offset,
        total_len: total_len_u64,
    } = layout(manifest.len(), elf_len)?;
    let total_len = usize::try_from(total_len_u64).map_err(|_| BundleError::LengthOverflow)?;

    let mut header = BootHeader {
        total_len: total_len_u64,
        manifest: ByteRange {
            offset: BOOT_HEADER_LEN as u64,
            len: u64::try_from(manifest.len()).map_err(|_| BundleError::LengthOverflow)?,
        },
        elf: ByteRange {
            offset: u64::try_from(elf_offset).map_err(|_| BundleError::LengthOverflow)?,
            len: u64::try_from(elf_len).map_err(|_| BundleError::LengthOverflow)?,
        },
        digest: [0; 32],
    };

    let mut bytes = Vec::with_capacity(total_len);
    bytes.resize(elf_offset, 0);
    bytes[..BOOT_HEADER_LEN].copy_from_slice(&header.encode_with_zero_digest());
    bytes[BOOT_HEADER_LEN..manifest_end].copy_from_slice(manifest);
    for elf in elfs {
        bytes.extend_from_slice(elf);
    }

    header.digest = digest_for(&header.encode(), &bytes[BOOT_HEADER_LEN..]);
    bytes[..BOOT_HEADER_LEN].copy_from_slice(&header.encode());
    Ok(bytes)
}

/// 入力順にELFを連結し、manifest v2の正規形MiniBundleを構築する。
/// image数は1〜4、各ELFは非空で、範囲はELF領域先頭からの相対値である。
/// 同名imageは許可し、manifestとbundleの上限を確保前に検査する。
pub fn build_multi(specs: &[ImageSpec<'_>]) -> Result<Vec<u8>, BundleError> {
    let (manifest, elf_len) = manifest::encode_multi(specs)?;
    assemble(&manifest, elf_len, specs.iter().map(|spec| spec.elf))
}

/// 可変長領域を借用し、manifest v1/v2、digest、ELF相対範囲を検証する。
pub fn parse(bytes: &[u8]) -> Result<Bundle<'_>, BundleError> {
    let header_bytes = bytes.get(..BOOT_HEADER_LEN).ok_or(BundleError::Header(
        minios_abi::boot::BootHeaderError::WrongLength,
    ))?;
    let header = BootHeader::decode(header_bytes).map_err(BundleError::Header)?;
    let actual_len = u64::try_from(bytes.len()).map_err(|_| BundleError::LengthOverflow)?;
    if header.total_len != actual_len {
        return Err(BundleError::LengthMismatch {
            declared: header.total_len,
            actual: bytes.len(),
        });
    }

    // digestは保存されたheader bytes自身に対して計算する。decode→encodeは旧minorを
    // 現行値へ書き換えるため再エンコード結果ではなくwire bytesを使う。
    let actual_digest = digest_for(header_bytes, &bytes[BOOT_HEADER_LEN..]);
    if actual_digest != header.digest {
        return Err(BundleError::DigestMismatch);
    }

    let manifest_start =
        usize::try_from(header.manifest.offset).map_err(|_| BundleError::LengthOverflow)?;
    let manifest_end = usize::try_from(
        header
            .manifest
            .offset
            .checked_add(header.manifest.len)
            .ok_or(BundleError::LengthOverflow)?,
    )
    .map_err(|_| BundleError::LengthOverflow)?;
    let elf_start = usize::try_from(header.elf.offset).map_err(|_| BundleError::LengthOverflow)?;
    let manifest_bytes = bytes
        .get(manifest_start..manifest_end)
        .ok_or(BundleError::LengthOverflow)?;
    let padding = bytes
        .get(manifest_end..elf_start)
        .ok_or(BundleError::LengthOverflow)?;
    if padding.iter().any(|byte| *byte != 0) {
        return Err(BundleError::NonZeroPadding);
    }
    let elf = bytes.get(elf_start..).ok_or(BundleError::LengthOverflow)?;
    let manifest = Manifest::parse(manifest_bytes).map_err(BundleError::Manifest)?;

    for (index, image) in manifest.images().enumerate() {
        if let Some(range) = image.elf()
            && range.end > header.elf.len
        {
            return Err(BundleError::ElfRangeOutOfBounds { index });
        }
    }

    Ok(Bundle {
        header,
        manifest,
        elf,
    })
}

fn digest_for(header_bytes: &[u8], variable_bytes: &[u8]) -> [u8; 32] {
    let mut canonical = [0_u8; BOOT_HEADER_LEN];
    canonical.copy_from_slice(header_bytes);
    // digestフィールドはheader bytesの56..88 (abi/src/boot.rsのencode参照)。
    canonical[56..88].fill(0);
    let mut hasher = Sha256::new();
    hasher.update(canonical);
    hasher.update(variable_bytes);
    hasher.finalize().into()
}

/// 小文字hex64桁のdigestを読む。CLIのdigest指定とtag fileで形式を共有する。
pub fn parse_digest(encoded: &str) -> Option<[u8; 32]> {
    store::decode_digest(encoded.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use minios_abi::{boot::BootHeaderError, manifest::ManifestError};

    // v2範囲検査を省く退行を、encoderに依存せず検出する。
    fn raw_v2(manifest: &[u8], elf: &[u8]) -> Vec<u8> {
        let elf_offset = (BOOT_HEADER_LEN + manifest.len() + 7) & !7;
        let header = BootHeader {
            total_len: (elf_offset + elf.len()) as u64,
            manifest: ByteRange {
                offset: BOOT_HEADER_LEN as u64,
                len: manifest.len() as u64,
            },
            elf: ByteRange {
                offset: elf_offset as u64,
                len: elf.len() as u64,
            },
            digest: [0; 32],
        };
        let mut bytes = vec![0; elf_offset];
        bytes[..BOOT_HEADER_LEN].copy_from_slice(&header.encode());
        bytes[BOOT_HEADER_LEN..BOOT_HEADER_LEN + manifest.len()].copy_from_slice(manifest);
        bytes.extend_from_slice(elf);
        let digest = digest_for(&bytes[..BOOT_HEADER_LEN], &bytes[BOOT_HEADER_LEN..]);
        bytes[56..88].copy_from_slice(&digest);
        bytes
    }

    // v2でimage順序、個別args、相対ELF範囲、決定性を保持する。
    #[test]
    fn builds_multi_images_deterministically() {
        let specs = [
            ImageSpec {
                name: "same",
                args: &["first", ""],
                elf: b"abc",
            },
            ImageSpec {
                name: "same",
                args: &["second"],
                elf: b"defg",
            },
        ];
        let bytes = build_multi(&specs).unwrap();
        assert_eq!(bytes, build_multi(&specs).unwrap());
        let bundle = parse(&bytes).unwrap();
        assert_eq!(bundle.manifest.version(), 2);
        assert_eq!(bundle.elf, b"abcdefg");
        let images: Vec<_> = bundle.manifest.images().collect();
        assert_eq!(images.len(), 2);
        assert_eq!(images[0].name(), "same");
        assert_eq!(images[0].args().collect::<Vec<_>>(), ["first", ""]);
        assert_eq!(images[0].elf(), Some(0..3));
        assert_eq!(images[1].args().collect::<Vec<_>>(), ["second"]);
        assert_eq!(images[1].elf(), Some(3..7));
    }

    #[test]
    fn multi_builder_enforces_image_and_argument_limits() {
        assert_eq!(
            build_multi(&[]),
            Err(BundleError::Manifest(ManifestError::MissingImage))
        );
        let make_specs = |count| {
            (0..count)
                .map(|_| ImageSpec {
                    name: "a",
                    args: &[],
                    elf: b"x",
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            parse(&build_multi(&make_specs(4)).unwrap())
                .unwrap()
                .manifest
                .images()
                .count(),
            4
        );
        assert_eq!(
            build_multi(&make_specs(5)),
            Err(BundleError::Manifest(ManifestError::TooManyImages))
        );
        for (args, expected) in [
            (
                vec![""; 17],
                BundleError::Manifest(ManifestError::TooManyArgs),
            ),
            (vec!["a\nb"], BundleError::ArgumentContainsLf { index: 0 }),
            (
                vec!["a\rb"],
                BundleError::Manifest(ManifestError::ArgumentContainsCarriageReturn),
            ),
            (
                vec!["a\0b"],
                BundleError::Manifest(ManifestError::ArgumentContainsNul),
            ),
        ] {
            assert_eq!(
                build_multi(&[ImageSpec {
                    name: "a",
                    args: &args,
                    elf: b"x"
                }]),
                Err(expected)
            );
        }
        assert!(
            build_multi(&[ImageSpec {
                name: "a",
                args: &[""; 16],
                elf: b"x"
            }])
            .is_ok()
        );
        assert_eq!(
            build_multi(&[ImageSpec {
                name: "a",
                args: &[],
                elf: b""
            }]),
            Err(BundleError::Manifest(ManifestError::MalformedElf))
        );
    }

    // parserがABIの重複keyと重複範囲の拒否を迂回する退行を検出する。
    #[test]
    fn v2_parser_preserves_abi_range_and_section_validation() {
        for (source, expected) in [
            (
                b"version=2\nimage=a\nelf=0,2\nimage=b\nelf=1,2\n".as_slice(),
                ManifestError::OverlappingElfRange,
            ),
            (
                b"version=2\nimage=a\nelf=0,2\nelf=2,1\n".as_slice(),
                ManifestError::InvalidOrder,
            ),
            (
                b"version=2\nimage=a\nelf=0,0\n".as_slice(),
                ManifestError::MalformedElf,
            ),
        ] {
            assert!(
                matches!(parse(&raw_v2(source, b"abc")), Err(BundleError::Manifest(error)) if error == expected)
            );
        }
    }

    #[test]
    fn multi_builder_enforces_aggregate_manifest_and_payload_caps() {
        let full = "x".repeat(256);
        let boundary = "x".repeat(150);
        let over = "x".repeat(151);
        let mut args = vec![full.as_str(); 15];
        args.push(&boundary);
        let bytes = build_multi(&[ImageSpec {
            name: "a",
            args: &args,
            elf: b"x",
        }])
        .unwrap();
        assert_eq!(parse(&bytes).unwrap().header.manifest.len, 4096);
        args[15] = &over;
        assert_eq!(
            build_multi(&[ImageSpec {
                name: "a",
                args: &args,
                elf: b"x"
            }]),
            Err(BundleError::Manifest(ManifestError::TooLong))
        );
        let elf = vec![0; BUNDLE_MAX_LEN as usize - 128];
        let bytes = build_multi(&[ImageSpec {
            name: "a",
            args: &[],
            elf: &elf,
        }])
        .unwrap();
        assert_eq!(bytes.len() as u64, BUNDLE_MAX_LEN);
        let elf = vec![0; elf.len() + 1];
        assert_eq!(
            build_multi(&[ImageSpec {
                name: "a",
                args: &[],
                elf: &elf
            }]),
            Err(BundleError::TooLarge)
        );
    }

    #[test]
    fn rejects_v2_ranges_outside_the_elf_region() {
        for manifest in [
            b"version=2\nimage=a\nelf=0,4\n".as_slice(),
            b"version=2\nimage=a\nelf=4,1\n".as_slice(),
            b"version=2\nimage=a\nelf=18446744073709551614,1\n".as_slice(),
        ] {
            assert!(matches!(
                parse(&raw_v2(manifest, b"abc")),
                Err(BundleError::ElfRangeOutOfBounds { index: 0 })
            ));
        }
        assert!(parse(&raw_v2(b"version=2\nimage=a\nelf=1,2\n", b"abc")).is_ok());
    }

    // Production break caught: build or parse stops preserving canonical manifest fields and ELF bytes.
    #[test]
    fn builds_and_parses_canonical_bundle() {
        let args = ["first", "second"];
        let elf = b"ELF fixture bytes";
        let bytes = build(ImageSpec {
            name: "hello",
            args: &args,
            elf,
        })
        .unwrap();

        let bundle = parse(&bytes).unwrap();

        assert_eq!(bundle.manifest.name(), "hello");
        assert_eq!(bundle.manifest.args().collect::<Vec<_>>(), args);
        assert_eq!(bundle.elf, elf);
        assert_eq!(bytes.len() % 8, elf.len() % 8);
    }

    // Production break caught: digest verification re-encodes the decoded header,
    // upgrading an older ABI minor byte and rejecting a valid legacy bundle.
    #[test]
    fn parses_a_bundle_built_with_an_older_abi_minor() {
        let mut bytes = build(ImageSpec {
            name: "a",
            args: &[],
            elf: b"elf",
        })
        .unwrap();
        bytes[10..12].copy_from_slice(&0_u16.to_le_bytes());
        let digest = digest_for(&bytes[..BOOT_HEADER_LEN], &bytes[BOOT_HEADER_LEN..]);
        bytes[56..88].copy_from_slice(&digest);

        let bundle = parse(&bytes).unwrap();

        assert_eq!(bundle.manifest.name(), "a");
        assert_eq!(bundle.elf, b"elf");
    }

    // Production break caught: digest validation omits the header, manifest, padding, or ELF region.
    #[test]
    fn rejects_corruption_in_every_digest_region() {
        let bytes = build(ImageSpec {
            name: "a",
            args: &[],
            elf: b"12345678",
        })
        .unwrap();
        let cases = [
            ("header", 56),
            ("manifest", BOOT_HEADER_LEN),
            ("padding", 113),
            ("ELF", 120),
        ];

        for (case, offset) in cases {
            let mut corrupted = bytes.clone();
            corrupted[offset] ^= 1;
            assert!(
                matches!(parse(&corrupted), Err(BundleError::DigestMismatch)),
                "{case}"
            );
        }
    }

    // Production break caught: the on-disk v1 header layout drifts from the pinned ABI bytes.
    #[test]
    fn canonical_header_prefix_matches_golden_bytes() {
        let header = BootHeader {
            total_len: 120,
            manifest: ByteRange { offset: 96, len: 8 },
            elf: ByteRange {
                offset: 104,
                len: 16,
            },
            digest: [0; 32],
        };
        let bytes = header.encode_with_zero_digest();

        assert_eq!(
            &bytes[..56],
            &[
                b'M', b'I', b'N', b'I', b'C', b'T', b'R', 0, 1, 0, 2, 0, 96, 0, 0, 0, 120, 0, 0, 0,
                0, 0, 0, 0, 96, 0, 0, 0, 0, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0, 104, 0, 0, 0, 0, 0, 0,
                0, 16, 0, 0, 0, 0, 0, 0, 0,
            ],
        );
    }

    // Production break caught: SHA-256 excludes bytes or hashes the stored digest instead of a zeroed digest field.
    #[test]
    fn digest_matches_the_hand_derived_domain() {
        let bytes = build(ImageSpec {
            name: "a",
            args: &[],
            elf: b"",
        })
        .unwrap();

        assert_eq!(bytes.len(), 120);
        assert_eq!(
            &bytes[56..88],
            &[
                0x4b, 0xda, 0x85, 0x82, 0x9b, 0x64, 0x0f, 0x03, 0x6e, 0x35, 0xe7, 0x3c, 0x33, 0x0f,
                0x18, 0x69, 0xc3, 0x5f, 0x12, 0xbd, 0x66, 0xde, 0x71, 0x14, 0x17, 0xfb, 0xa8, 0xcb,
                0xae, 0x92, 0xe0, 0xd4,
            ],
        );
        assert_eq!(&bytes[96..113], b"version=1\nname=a\n");
        assert_eq!(&bytes[113..120], &[0; 7]);
    }

    // Production break caught: builder rejects the largest payload that still fits the 6 MiB boot window.
    #[test]
    fn accepts_the_maximum_total_bundle_length() {
        let elf = vec![0x5a; BUNDLE_MAX_LEN as usize - 120];

        let bytes = build(ImageSpec {
            name: "a",
            args: &[],
            elf: &elf,
        })
        .unwrap();

        assert_eq!(bytes.len(), 6 * 1024 * 1024);
        assert_eq!(parse(&bytes).unwrap().elf.len(), 6 * 1024 * 1024 - 120);
    }

    // Production break caught: builder writes an ELF larger than the entire 6 MiB boot window.
    #[test]
    fn rejects_an_elf_one_byte_larger_than_the_boot_window() {
        let elf = vec![0; BUNDLE_MAX_LEN as usize + 1];

        assert_eq!(
            build(ImageSpec {
                name: "a",
                args: &[],
                elf: &elf,
            }),
            Err(BundleError::TooLarge)
        );
    }

    // Production break caught: parser accepts non-zero alignment bytes after a valid digest is recomputed.
    #[test]
    fn rejects_non_zero_padding_in_an_otherwise_valid_bundle() {
        let mut bytes = build(ImageSpec {
            name: "a",
            args: &[],
            elf: b"",
        })
        .unwrap();
        bytes[113] = 1;
        bytes[56..88].copy_from_slice(&[
            0x5c, 0xd6, 0x66, 0xed, 0x09, 0xee, 0xf0, 0x55, 0xde, 0x99, 0xc3, 0xee, 0xb6, 0x8a,
            0xb8, 0x0d, 0x73, 0xb0, 0xa8, 0xfa, 0x36, 0x10, 0xa9, 0xcb, 0x5c, 0xa2, 0x63, 0x68,
            0x7e, 0x5e, 0xbd, 0x87,
        ]);

        assert!(matches!(parse(&bytes), Err(BundleError::NonZeroPadding)));
    }

    // Production break caught: parser reads variable regions before rejecting a short or malformed fixed header.
    #[test]
    fn propagates_malformed_header_errors() {
        assert!(matches!(
            parse(&[0; BOOT_HEADER_LEN - 1]),
            Err(BundleError::Header(BootHeaderError::WrongLength))
        ));

        let mut wrong_magic = build(ImageSpec {
            name: "a",
            args: &[],
            elf: b"",
        })
        .unwrap();
        wrong_magic[0] = b'X';
        assert!(matches!(
            parse(&wrong_magic),
            Err(BundleError::Header(BootHeaderError::WrongMagic))
        ));
    }

    // Production break caught: parser hashes bytes before validating header layout and declared total length.
    #[test]
    fn rejects_malformed_layout_and_total_length() {
        let bytes = build(ImageSpec {
            name: "a",
            args: &[],
            elf: b"",
        })
        .unwrap();

        let mut unaligned_elf = bytes.clone();
        unaligned_elf[40..48].copy_from_slice(&121_u64.to_le_bytes());
        assert!(matches!(
            parse(&unaligned_elf),
            Err(BundleError::Header(BootHeaderError::ElfNotAligned))
        ));

        let mut trailing_byte = bytes;
        trailing_byte.push(0);
        assert!(matches!(
            parse(&trailing_byte),
            Err(BundleError::LengthMismatch {
                declared: 120,
                actual: 121,
            })
        ));
    }

    // Production break caught: parser accepts an ABI-invalid manifest once its digest is internally consistent.
    #[test]
    fn propagates_manifest_errors_after_integrity_checks() {
        let mut bytes = build(ImageSpec {
            name: "a",
            args: &[],
            elf: b"",
        })
        .unwrap();
        bytes[111] = b'/';
        bytes[56..88].copy_from_slice(&[
            0x9c, 0x74, 0x60, 0xab, 0x14, 0xc8, 0x13, 0x21, 0xbb, 0xaf, 0x98, 0xb6, 0xd1, 0x62,
            0xd8, 0x72, 0xe2, 0x55, 0xce, 0xb5, 0x2e, 0x44, 0x70, 0xba, 0xf3, 0x9f, 0x10, 0x4a,
            0x15, 0xf5, 0x4f, 0x3c,
        ]);

        assert!(matches!(
            parse(&bytes),
            Err(BundleError::Manifest(ManifestError::InvalidName))
        ));
    }

    // Production break caught: builder bypasses the pinned manifest grammar for names and arguments.
    #[test]
    fn builder_propagates_manifest_validation_errors() {
        assert_eq!(
            build(ImageSpec {
                name: "../escape",
                args: &[],
                elf: b"elf",
            }),
            Err(BundleError::Manifest(ManifestError::InvalidName))
        );
    }

    // Production break caught: an embedded LF lets one source argument encode as multiple manifest arguments.
    #[test]
    fn rejects_arguments_that_cannot_round_trip_canonically() {
        let injected = ["first\narg=second"];
        assert_eq!(
            build(ImageSpec {
                name: "a",
                args: &injected,
                elf: b"elf",
            }),
            Err(BundleError::ArgumentContainsLf { index: 0 })
        );

        let canonical = ["first", "arg=second"];
        let bytes = build(ImageSpec {
            name: "a",
            args: &canonical,
            elf: b"elf",
        })
        .unwrap();
        let parsed = parse(&bytes).unwrap();
        assert_eq!(parsed.manifest.args().collect::<Vec<_>>(), canonical);
        assert_eq!(parsed.manifest.args().count(), 2);
    }

    // Production break caught: the host emits a source argument containing CR
    // instead of surfacing the pinned ABI's typed argument-byte error.
    #[test]
    fn builder_rejects_carriage_return_with_the_abi_manifest_error() {
        assert_eq!(
            build(ImageSpec {
                name: "a",
                args: &["first\rsecond"],
                elf: b"elf",
            }),
            Err(BundleError::Manifest(
                ManifestError::ArgumentContainsCarriageReturn
            ))
        );
    }

    // Production break caught: the published bundle limit drifts from
    // the pinned ABI boot window that builders and CLIs enforce.
    #[test]
    fn published_bundle_limit_matches_the_pinned_abi() {
        assert_eq!(MAX_BUNDLE_LEN, BUNDLE_MAX_LEN);
        assert_eq!(MAX_BUNDLE_LEN, 6 * 1024 * 1024);
    }

    // Production break caught: digest display diverges from the lowercase
    // hex shared by store paths, tag files, and CLI success output.
    #[test]
    fn formats_digests_as_lowercase_hex() {
        assert_eq!(
            format_digest([
                0x4b, 0xda, 0x85, 0x82, 0x9b, 0x64, 0x0f, 0x03, 0x6e, 0x35, 0xe7, 0x3c, 0x33, 0x0f,
                0x18, 0x69, 0xc3, 0x5f, 0x12, 0xbd, 0x66, 0xde, 0x71, 0x14, 0x17, 0xfb, 0xa8, 0xcb,
                0xae, 0x92, 0xe0, 0xd4,
            ]),
            "4bda85829b640f036e35e73c330f1869c35f12bd66de711417fba8cbae92e0d4"
        );
        assert_eq!(
            format_digest([0; 32]),
            "0000000000000000000000000000000000000000000000000000000000000000"
        );
        assert_eq!(
            format_digest([0xff; 32]),
            "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"
        );
    }

    // Production break caught: LF splitting lets an overlong logical source argument bypass ARG_MAX_LEN.
    #[test]
    fn rejects_overlong_source_argument_even_if_lf_would_split_it() {
        let argument = format!("{}\narg=", "a".repeat(256));
        assert_eq!(argument.len(), 261);
        assert_eq!(
            build(ImageSpec {
                name: "a",
                args: &[&argument],
                elf: b"elf",
            }),
            Err(BundleError::Manifest(ManifestError::ArgumentTooLong))
        );
    }

    // Production break caught: digest references and tag files drift apart,
    // so export accepts a digest that resolve rejects or vice versa.
    #[test]
    fn parses_only_lowercase_hex_digests() {
        assert_eq!(parse_digest(&"ab".repeat(32)), Some([0xab; 32]));
        assert_eq!(parse_digest(&"00".repeat(32)), Some([0x00; 32]));
        for encoded in [
            "ab".repeat(31),
            "ab".repeat(33),
            "AB".repeat(32),
            format!("{}g{}", "a".repeat(62), "b"),
            String::new(),
        ] {
            assert_eq!(parse_digest(&encoded), None, "must not parse {encoded:?}");
        }
    }
}
