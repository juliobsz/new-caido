//! RFC 6455 framing. Control messages can interrupt fragmented data.
//! With extensions disabled every RSV bit must be clear.
use std::io::{self, ErrorKind};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Opcode {
    Text = 1,
    Binary = 2,
    Close = 8,
    Ping = 9,
    Pong = 10,
}

impl Opcode {
    pub(crate) fn decode(value: u8) -> Option<Self> {
        Some(match value {
            1 => Self::Text,
            2 => Self::Binary,
            8 => Self::Close,
            9 => Self::Ping,
            10 => Self::Pong,
            _ => return None,
        })
    }
    pub fn is_control(self) -> bool {
        self as u8 >= 8
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WsMessage {
    pub opcode: Opcode,
    pub payload: Vec<u8>,
}

fn invalid(reason: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, reason)
}

impl WsMessage {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            opcode: Opcode::Text,
            payload: text.into().into_bytes(),
        }
    }
    pub fn binary(bytes: impl Into<Vec<u8>>) -> Self {
        Self {
            opcode: Opcode::Binary,
            payload: bytes.into(),
        }
    }
    pub fn close_code(&self) -> Option<u16> {
        if self.opcode != Opcode::Close {
            return None;
        }
        Some(u16::from_be_bytes(self.payload.get(..2)?.try_into().ok()?))
    }
    pub fn validate(&self) -> io::Result<()> {
        if self.payload.len() > MAX_MESSAGE_BYTES
            || (self.opcode.is_control() && self.payload.len() > 125)
        {
            return Err(invalid("WebSocket message too large"));
        }
        let text = match self.opcode {
            Opcode::Text => &self.payload[..],
            Opcode::Close if !self.payload.is_empty() => {
                if !matches!(
                    self.close_code(),
                    Some(1000..=1003 | 1007..=1014 | 3000..=4999)
                ) {
                    return Err(invalid("invalid close code"));
                }
                &self.payload[2..]
            }
            _ => return Ok(()),
        };
        std::str::from_utf8(text).map_err(|_| invalid("invalid WebSocket UTF-8"))?;
        Ok(())
    }
}

fn mask(bytes: &mut [u8], key: [u8; 4]) {
    for (i, b) in bytes.iter_mut().enumerate() {
        *b ^= key[i % 4];
    }
}

pub(super) struct Decoder<R> {
    input: R,
    masked: bool,
    partial: Option<WsMessage>,
}

impl<R: AsyncRead + Unpin> Decoder<R> {
    pub(super) fn new(input: R, masked: bool) -> Self {
        Self {
            input,
            masked,
            partial: None,
        }
    }
    pub(super) async fn next(&mut self) -> io::Result<WsMessage> {
        loop {
            let first = self.input.read_u8().await?;
            let second = self.input.read_u8().await?;
            let fin = first & 128 != 0;
            let continuation = first & 15 == 0;
            let opcode = if continuation {
                self.partial
                    .as_ref()
                    .ok_or_else(|| invalid("unexpected continuation"))?
                    .opcode
            } else {
                Opcode::decode(first & 15).ok_or_else(|| invalid("unknown opcode"))?
            };
            if first & 112 != 0 || (second & 128 != 0) != self.masked {
                return Err(invalid("invalid RSV or masking bit"));
            }
            if opcode.is_control() && (!fin || second & 127 > 125) {
                return Err(invalid("invalid control frame"));
            }
            if !continuation && !opcode.is_control() && self.partial.is_some() {
                return Err(invalid("interleaved data frames"));
            }
            let length = match second & 127 {
                126 => {
                    let n = self.input.read_u16().await?;
                    if n < 126 {
                        return Err(invalid("noncanonical length"));
                    }
                    u64::from(n)
                }
                127 => {
                    let n = self.input.read_u64().await?;
                    if !(65536..=i64::MAX as u64).contains(&n) {
                        return Err(invalid("invalid 64-bit length"));
                    }
                    n
                }
                n => u64::from(n),
            };
            let mut msg = if continuation {
                self.partial.take().unwrap()
            } else {
                WsMessage {
                    opcode,
                    payload: Vec::new(),
                }
            };
            let offset = msg.payload.len();
            if length > (MAX_MESSAGE_BYTES - offset) as u64 {
                return Err(invalid("WebSocket message too large"));
            }
            let mut key = [0; 4];
            if self.masked {
                self.input.read_exact(&mut key).await?;
            }
            msg.payload.resize(offset + length as usize, 0);
            let frame = &mut msg.payload[offset..];
            self.input.read_exact(frame).await?;
            if self.masked {
                mask(frame, key);
            }
            if fin {
                msg.validate()?;
                return Ok(msg);
            }
            self.partial = Some(msg);
        }
    }
}

pub(super) async fn write(
    out: &mut (impl AsyncWrite + Unpin),
    msg: &WsMessage,
    masked: bool,
) -> io::Result<()> {
    msg.validate()?;
    let mut head = vec![128 | msg.opcode as u8];
    let flag = if masked { 128 } else { 0 };
    match msg.payload.len() {
        n @ 0..=125 => head.push(flag | n as u8),
        n @ 126..=65535 => {
            head.push(flag | 126);
            head.extend((n as u16).to_be_bytes());
        }
        n => {
            head.push(flag | 127);
            head.extend((n as u64).to_be_bytes());
        }
    }
    if masked {
        let key = rand::random::<[u8; 4]>();
        head.extend(key);
        out.write_all(&head).await?;
        let mut bytes = msg.payload.clone();
        mask(&mut bytes, key);
        out.write_all(&bytes).await?;
    } else {
        out.write_all(&head).await?;
        out.write_all(&msg.payload).await?;
    }
    out.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn lengths_and_masking() {
        for masked in [true, false] {
            for n in [0, 125, 126, 65535, 65536] {
                let msg = WsMessage::binary(vec![42; n]);
                let mut wire = Vec::new();
                write(&mut wire, &msg, masked).await.unwrap();
                assert_eq!(Decoder::new(&wire[..], masked).next().await.unwrap(), msg);
                assert!(Decoder::new(&wire[..], !masked).next().await.is_err());
            }
        }
    }
    #[tokio::test]
    async fn rejects_invalid_frames() {
        for bytes in [
            &[0x80, 0][..],
            &[0x09, 0],
            &[0xc1, 0],
            &[0x81, 1, 255],
            &[0x88, 2, 3, 237],
            &[0x82, 126, 0, 1, 0],
            &[1, 0, 2, 0],
        ] {
            assert_eq!(
                Decoder::new(bytes, false).next().await.unwrap_err().kind(),
                ErrorKind::InvalidData
            );
        }
    }
}
