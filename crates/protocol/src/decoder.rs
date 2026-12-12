use minios_abi::control::{FRAME_HEADER_LEN, FrameHeader, FrameKind};

use crate::ProtocolError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub kind: FrameKind,
    pub payload: Vec<u8>,
}

#[derive(Default)]
pub struct Decoder {
    buffer: Vec<u8>,
}

impl Decoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// `bytes`を足し、完成したframeを順に返す。
    ///
    /// 不正なheaderに当たると、同じ呼び出しで先に完成したframeも返さずに
    /// `Err`になる。errorより前のframeも要る呼び出し側は[`Self::push_into`]を使う。
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<Frame>, ProtocolError> {
        let mut frames = Vec::new();
        self.push_into(bytes, &mut frames)?;
        Ok(frames)
    }

    /// `bytes`を足し、完成したframeを順に`frames`の末尾へ加える。
    ///
    /// 不正なheaderに当たると`Err`を返すが、その前に完成したframeは`frames`に
    /// 残る。UARTのbytesがどこで区切られて届いても、errorより前のframeと
    /// error自体は変わらない。
    pub fn push_into(
        &mut self,
        bytes: &[u8],
        frames: &mut Vec<Frame>,
    ) -> Result<(), ProtocolError> {
        self.buffer.extend_from_slice(bytes);

        let mut consumed = 0;

        while self.buffer.len() - consumed >= FRAME_HEADER_LEN {
            let header =
                match FrameHeader::decode(&self.buffer[consumed..consumed + FRAME_HEADER_LEN]) {
                    Ok(header) => header,
                    Err(error) => {
                        self.buffer.clear();
                        return Err(ProtocolError::Header(error));
                    }
                };
            let payload_len = header.payload_len as usize;
            let frame_len = FRAME_HEADER_LEN + payload_len;

            if self.buffer.len() - consumed < frame_len {
                break;
            }

            let payload_start = consumed + FRAME_HEADER_LEN;
            frames.push(Frame {
                kind: header.kind,
                payload: self.buffer[payload_start..payload_start + payload_len].to_vec(),
            });
            consumed += frame_len;
        }

        if consumed > 0 {
            self.buffer.drain(..consumed);
        }

        Ok(())
    }

    /// UARTの終端で、未完了frameが残っていないことを確認する。
    pub fn finish(&self) -> Result<(), ProtocolError> {
        if self.buffer.is_empty() {
            Ok(())
        } else {
            Err(ProtocolError::TruncatedFrame)
        }
    }
}

/// host→guestのframeをcanonical bytesへ組み立てる。
///
/// 受信側と同じABIの`FrameHeader::decode`が拒否する長さなら`None`を返す。
/// 全kindに共通の64 KiB、`STDIN`のguest staging上限である4 KiB、READYや
/// EXITの固定長がこれに当たる。上限を超える入力をchunkへ分けるのは
/// 呼び出し側の責任である。
pub fn encode_frame(kind: FrameKind, payload: &[u8]) -> Option<Vec<u8>> {
    let payload_len = u32::try_from(payload.len()).ok()?;
    let header = FrameHeader { kind, payload_len }.encode();
    FrameHeader::decode(&header).ok()?;
    let mut bytes = header.to_vec();
    bytes.extend_from_slice(payload);
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::{Decoder, Frame};
    use minios_abi::{
        control::{FRAME_HEADER_LEN, FRAME_MAX_PAYLOAD_LEN, FrameKind, ReadyPayload},
        syscall::MAX_READ_LEN,
    };

    // Production break caught: retaining only the current UART chunk instead of
    // buffering it loses a frame split at any byte boundary.
    #[test]
    fn decodes_a_frame_one_byte_at_a_time() {
        let encoded = encode_test_frame(FrameKind::Stdout, b"hello");
        let mut decoder = Decoder::new();
        let mut frames = Vec::new();

        for byte in encoded {
            frames.extend(decoder.push(&[byte]).unwrap());
        }

        assert_eq!(
            frames,
            vec![Frame {
                kind: FrameKind::Stdout,
                payload: b"hello".to_vec(),
            }]
        );
    }

    // Production break caught: stopping after the first complete frame drops
    // concatenated UART frames or returns them out of order.
    #[test]
    fn returns_concatenated_frames_in_order() {
        let mut encoded = encode_test_frame(FrameKind::Stdout, b"first");
        encoded.extend_from_slice(&encode_test_frame(FrameKind::Stderr, b"second"));

        assert_eq!(
            Decoder::new().push(&encoded).unwrap(),
            vec![
                Frame {
                    kind: FrameKind::Stdout,
                    payload: b"first".to_vec(),
                },
                Frame {
                    kind: FrameKind::Stderr,
                    payload: b"second".to_vec(),
                },
            ]
        );
    }

    // Production break caught: accepting only a preferred chunk boundary fails
    // when the transport splits the same frame at a different byte.
    #[test]
    fn decodes_a_frame_at_every_two_chunk_split_point() {
        let encoded = encode_test_frame(FrameKind::Diagnostic, b"split points");
        let expected = vec![Frame {
            kind: FrameKind::Diagnostic,
            payload: b"split points".to_vec(),
        }];

        for split in 0..=encoded.len() {
            let mut decoder = Decoder::new();
            let mut frames = decoder.push(&encoded[..split]).unwrap();
            frames.extend(decoder.push(&encoded[split..]).unwrap());
            assert_eq!(frames, expected, "split at byte {split}");
        }
    }

    // Catches the completeness check counting the bytes of frames already
    // taken from the buffer: a second frame still missing its tail must wait
    // for the next push, wherever the transport splits the two frames.
    #[test]
    fn decodes_two_frames_at_every_two_chunk_split_point() {
        let mut encoded = encode_test_frame(FrameKind::Stdout, b"first");
        encoded.extend_from_slice(&encode_test_frame(FrameKind::Stderr, b"second"));
        let expected = vec![
            Frame {
                kind: FrameKind::Stdout,
                payload: b"first".to_vec(),
            },
            Frame {
                kind: FrameKind::Stderr,
                payload: b"second".to_vec(),
            },
        ];

        for split in 0..=encoded.len() {
            let mut decoder = Decoder::new();
            let mut frames = decoder.push(&encoded[..split]).unwrap();
            frames.extend(decoder.push(&encoded[split..]).unwrap());
            assert_eq!(frames, expected, "split at byte {split}");
            assert_eq!(decoder.finish(), Ok(()), "split at byte {split}");
        }
    }

    // Production break caught: interpreting an incomplete header as a complete
    // frame discards the bytes before its payload can arrive.
    #[test]
    fn retains_a_complete_header_until_its_payload_arrives() {
        let encoded = encode_test_frame(FrameKind::Stdout, b"payload");
        let mut decoder = Decoder::new();

        assert_eq!(decoder.push(&encoded[..12]).unwrap(), Vec::<Frame>::new());
        assert_eq!(
            decoder.push(&encoded[12..]).unwrap(),
            vec![Frame {
                kind: FrameKind::Stdout,
                payload: b"payload".to_vec(),
            }]
        );
    }

    // Production break caught: draining an incomplete payload loses its prefix
    // when the rest of the frame arrives later.
    #[test]
    fn retains_an_incomplete_payload_until_complete() {
        let encoded = encode_test_frame(FrameKind::Stderr, b"payload");
        let mut decoder = Decoder::new();

        assert_eq!(decoder.push(&encoded[..14]).unwrap(), Vec::<Frame>::new());
        assert_eq!(
            decoder.push(&encoded[14..]).unwrap(),
            vec![Frame {
                kind: FrameKind::Stderr,
                payload: b"payload".to_vec(),
            }]
        );
    }

    // Production break caught: treating an allowed empty payload as incomplete
    // prevents empty stdout frames from being delivered.
    #[test]
    fn decodes_an_allowed_zero_length_frame() {
        assert_eq!(
            Decoder::new()
                .push(&encode_test_frame(FrameKind::Stdout, b""))
                .unwrap(),
            vec![Frame {
                kind: FrameKind::Stdout,
                payload: Vec::new(),
            }]
        );
    }

    // Production break caught: imposing a lower decoder-local payload cap
    // rejects a payload accepted by the pinned ABI.
    #[test]
    fn decodes_a_64_kib_payload() {
        let payload = vec![0xA5; 64 * 1024];

        assert_eq!(
            Decoder::new()
                .push(&encode_test_frame(FrameKind::Stdout, &payload))
                .unwrap(),
            vec![Frame {
                kind: FrameKind::Stdout,
                payload,
            }]
        );
    }

    // Production break caught: valid fixed-size control payloads are rejected,
    // reordered, or decoded with a layout different from the pinned ABI.
    #[test]
    fn decodes_valid_ready_and_exit_frames_with_exact_payload_bytes() {
        let ready_bytes = [1, 0, 0, 0];
        let exit_bytes = [42, 0, 0, 0];
        let mut encoded = encode_test_frame(FrameKind::Ready, &ready_bytes);
        encoded.extend_from_slice(&encode_test_frame(FrameKind::Exit, &exit_bytes));

        let frames = Decoder::new().push(&encoded).unwrap();

        assert_eq!(
            frames,
            vec![
                Frame {
                    kind: FrameKind::Ready,
                    payload: ready_bytes.to_vec(),
                },
                Frame {
                    kind: FrameKind::Exit,
                    payload: exit_bytes.to_vec(),
                },
            ]
        );
        assert_eq!(
            ReadyPayload::decode(&frames[0].payload),
            Ok(ReadyPayload {
                abi_major: 1,
                abi_minor: 0,
            })
        );
        assert_eq!(
            u32::from_le_bytes(frames[1].payload.as_slice().try_into().unwrap()),
            42
        );
    }

    // Production break caught: skipping ABI header validation accepts an
    // oversized payload declaration and leaves the stream waiting forever.
    #[test]
    fn rejects_a_payload_length_over_64_kib() {
        assert_eq!(
            Decoder::new().push(&encode_test_header(FrameKind::Stdout, 64 * 1024 + 1)),
            Err(crate::ProtocolError::Header(
                minios_abi::control::ControlError::PayloadTooLarge
            ))
        );
    }

    // Production break caught: scanning after a malformed header silently
    // resynchronizes to a later valid frame in the same UART delivery.
    #[test]
    fn rejects_invalid_magic_without_resynchronizing_the_same_push() {
        let mut bytes = encode_test_header(FrameKind::Stdout, 0);
        bytes[0] = b'X';
        bytes.extend_from_slice(&encode_test_frame(FrameKind::Stdout, b"later"));

        assert_eq!(
            Decoder::new().push(&bytes),
            Err(crate::ProtocolError::Header(
                minios_abi::control::ControlError::WrongMagic
            ))
        );
    }

    // Production break caught: retaining malformed bytes after an error makes
    // a valid frame from a later, separate push fail too.
    #[test]
    fn recovers_with_a_valid_frame_in_a_subsequent_push() {
        let mut malformed = encode_test_header(FrameKind::Stdout, 0);
        malformed[0] = b'X';
        let mut decoder = Decoder::new();

        assert_eq!(
            decoder.push(&malformed),
            Err(crate::ProtocolError::Header(
                minios_abi::control::ControlError::WrongMagic
            ))
        );
        assert_eq!(
            decoder
                .push(&encode_test_frame(FrameKind::Stdout, b"recovered"))
                .unwrap(),
            vec![Frame {
                kind: FrameKind::Stdout,
                payload: b"recovered".to_vec(),
            }]
        );
    }

    // Characterization contract: a later malformed header must discard frames
    // already decoded from this push, clear retained bytes, and never scan to
    // a valid frame later in those same bytes.
    #[test]
    fn discards_earlier_complete_frames_when_a_later_header_is_malformed() {
        let mut bytes = encode_test_frame(FrameKind::Stdout, b"discarded");
        let mut malformed = encode_test_header(FrameKind::Stdout, 0);
        malformed[0] = b'X';
        bytes.extend_from_slice(&malformed);
        bytes.extend_from_slice(&encode_test_frame(FrameKind::Stdout, b"not scanned"));
        let mut decoder = Decoder::new();

        assert_eq!(
            decoder.push(&bytes),
            Err(crate::ProtocolError::Header(
                minios_abi::control::ControlError::WrongMagic
            ))
        );
        assert_eq!(
            decoder
                .push(&encode_test_frame(FrameKind::Stdout, b"later"))
                .unwrap(),
            vec![Frame {
                kind: FrameKind::Stdout,
                payload: b"later".to_vec(),
            }]
        );
    }

    // Catches dropping the frames already decoded in the same push when a
    // later header is malformed: whether the caller saw a frame then depended
    // on where the UART read happened to split the stream.
    #[test]
    fn push_into_keeps_frames_before_a_malformed_header_at_every_split() {
        let mut bytes = encode_test_frame(FrameKind::Stdout, b"last words\n");
        bytes.extend_from_slice(b"corrupt bytes, not a frame header");

        for split in 0..=bytes.len() {
            let mut decoder = Decoder::new();
            let mut frames = Vec::new();
            let result = decoder
                .push_into(&bytes[..split], &mut frames)
                .and_then(|()| decoder.push_into(&bytes[split..], &mut frames));

            assert_eq!(
                frames,
                vec![Frame {
                    kind: FrameKind::Stdout,
                    payload: b"last words\n".to_vec(),
                }],
                "split at byte {split}"
            );
            assert_eq!(
                result,
                Err(crate::ProtocolError::Header(
                    minios_abi::control::ControlError::WrongMagic
                )),
                "split at byte {split}"
            );
        }
    }

    // Characterization contract: the decoder delegates Ready's fixed payload
    // length validation to the pinned ABI header decoder.
    #[test]
    fn rejects_ready_with_a_non_four_byte_payload_length() {
        assert_eq!(
            Decoder::new().push(&encode_test_header(FrameKind::Ready, 3)),
            Err(crate::ProtocolError::Header(
                minios_abi::control::ControlError::WrongFixedPayloadLength
            ))
        );
    }

    // Characterization contract: the decoder delegates Exit's fixed payload
    // length validation to the pinned ABI header decoder.
    #[test]
    fn rejects_exit_with_a_non_four_byte_payload_length() {
        assert_eq!(
            Decoder::new().push(&encode_test_header(FrameKind::Exit, 5)),
            Err(crate::ProtocolError::Header(
                minios_abi::control::ControlError::WrongFixedPayloadLength
            ))
        );
    }

    // Golden contract: the host-to-guest Stdin frame and its EOF sentinel must
    // keep the exact ABI byte layout so the kernel staging can decode them.
    #[test]
    fn encodes_stdin_and_eof_frames_with_exact_bytes() {
        let data = super::encode_frame(FrameKind::Stdin, b"hi").unwrap();
        assert_eq!(
            data,
            vec![b'M', b'C', b'F', b'1', 7, 0, 0, 0, 2, 0, 0, 0, b'h', b'i']
        );
        let eof = super::encode_frame(FrameKind::Stdin, b"").unwrap();
        assert_eq!(eof, vec![b'M', b'C', b'F', b'1', 7, 0, 0, 0, 0, 0, 0, 0]);
        // 自分のdecoderで往復してkindとpayloadが一致することも確認する。
        let frames = Decoder::new().push(&data).unwrap();
        assert_eq!(
            frames,
            vec![Frame {
                kind: FrameKind::Stdin,
                payload: b"hi".to_vec(),
            }]
        );
    }

    // Catches the encoder building a frame that the guest's decoder rejects:
    // the same ABI checks bound every kind at 64 KiB, Stdin at the 4 KiB
    // kernel staging, and Ready at its fixed payload length. Each limit
    // itself still encodes and decodes back.
    #[test]
    fn encode_frame_refuses_frames_the_abi_decoder_rejects() {
        for (kind, limit) in [
            (FrameKind::Stdin, MAX_READ_LEN),
            (FrameKind::Stdout, FRAME_MAX_PAYLOAD_LEN as usize),
        ] {
            let payload = vec![0x5a; limit];
            let frame = super::encode_frame(kind, &payload).unwrap();
            assert_eq!(frame.len(), FRAME_HEADER_LEN + limit);
            assert_eq!(
                Decoder::new().push(&frame).unwrap(),
                vec![Frame { kind, payload }]
            );
            assert_eq!(super::encode_frame(kind, &vec![0x5a; limit + 1]), None);
        }
        assert!(super::encode_frame(FrameKind::Ready, &[1, 0, 0, 0]).is_some());
        assert_eq!(super::encode_frame(FrameKind::Ready, &[1, 0, 0]), None);
    }

    // Catches treating EOF with a partial header or payload as a valid stream,
    // which lets a caller report success after silently dropping control data.
    #[test]
    fn finish_rejects_a_truncated_frame() {
        for truncated in [
            b"MCF1".as_slice(),
            &encode_test_frame(FrameKind::Stdout, b"payload")[..14],
        ] {
            let mut decoder = Decoder::new();
            assert_eq!(decoder.push(truncated).unwrap(), Vec::<Frame>::new());
            assert_eq!(decoder.finish(), Err(crate::ProtocolError::TruncatedFrame));
        }
    }

    fn encode_test_frame(kind: FrameKind, payload: &[u8]) -> Vec<u8> {
        let mut encoded = encode_test_header(kind, payload.len() as u32);
        encoded.extend_from_slice(payload);
        encoded
    }

    fn encode_test_header(kind: FrameKind, payload_len: u32) -> Vec<u8> {
        let kind = match kind {
            FrameKind::Ready => 1,
            FrameKind::Stdout => 2,
            FrameKind::Stderr => 3,
            FrameKind::Exit => 4,
            FrameKind::GuestError => 5,
            FrameKind::Diagnostic => 6,
            FrameKind::Stdin => 7,
            FrameKind::ProcExit => 8,
        };
        let mut encoded = Vec::with_capacity(12);
        encoded.extend_from_slice(b"MCF1");
        encoded.push(kind);
        encoded.extend_from_slice(&[0, 0, 0]);
        encoded.extend_from_slice(&payload_len.to_le_bytes());
        encoded
    }
}
