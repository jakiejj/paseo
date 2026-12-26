use std::collections::BTreeMap;

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const PROTOCOL: u32 = 1;

pub const MAX_FRAME: usize = 16 << 20;

pub const RING_BYTES: usize = 1 << 20;

pub const DATA_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct Size {
    pub cols: u16,
    pub rows: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    Hello {
        version: String,
    },
    Create {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        cmd: String,
        #[serde(default)]
        args: Vec<String>,
        cwd: String,
        #[serde(default)]
        env: BTreeMap<String, String>,
        size: Size,
    },
    Write {
        id: String,
    },
    Resize {
        id: String,
        size: Size,
    },
    Read {
        id: String,
        from_offset: u64,
    },
    Kill {
        id: String,
    },
    List,
    Forget {
        id: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hello {
    pub version: String,
    pub protocol: u32,
    pub pid: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Created {
    pub id: String,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub tty: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadStart {
    pub start: u64,
    pub end: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TermEntry {
    pub id: String,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub tty: Option<String>,
    pub running: bool,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub signal: Option<i32>,
    pub size: Size,
    pub start: u64,
    pub end: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "ev", rename_all = "snake_case")]
pub enum Event {
    Data {
        offset: u64,
    },
    Exit {
        exit_code: i32,
        #[serde(default)]
        signal: Option<i32>,
    },
    Eof,
}

pub struct Frame {
    pub head: serde_json::Value,
    pub data: Bytes,
}

fn too_big() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, "pty-holder frame too big")
}

pub async fn write_frame<W: AsyncWrite + Unpin>(
    w: &mut W,
    head: &serde_json::Value,
    data: &[u8],
) -> std::io::Result<()> {
    let head = serde_json::to_vec(head)?;
    let len = 4 + head.len() + data.len();
    if len > MAX_FRAME {
        return Err(too_big());
    }
    let mut buf = Vec::with_capacity(8 + head.len() + data.len());
    buf.extend_from_slice(&(len as u32).to_be_bytes());
    buf.extend_from_slice(&(head.len() as u32).to_be_bytes());
    buf.extend_from_slice(&head);
    buf.extend_from_slice(data);
    w.write_all(&buf).await?;
    w.flush().await
}

pub async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> std::io::Result<Option<Frame>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_be_bytes(len) as usize;
    if !(4..=MAX_FRAME).contains(&len) {
        return Err(too_big());
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf).await?;
    let head_len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    if head_len > len - 4 {
        return Err(too_big());
    }
    let head = serde_json::from_slice(&buf[4..4 + head_len])?;
    let data = Bytes::from(buf).slice(4 + head_len..);
    Ok(Some(Frame { head, data }))
}

pub fn socket_path(home: &std::path::Path, version: &str) -> std::path::PathBuf {
    let v: String = version
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    home.join(format!("pty-{v}.sock"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn frames_round_trip() -> anyhow::Result<()> {
        let (mut a, mut b) = tokio::io::duplex(1024);
        write_frame(&mut a, &json!({"req": 1, "op": "list"}), b"").await?;
        write_frame(
            &mut a,
            &json!({"req": 2, "op": "write", "id": "t"}),
            b"hi\r",
        )
        .await?;
        drop(a);
        let f = read_frame(&mut b)
            .await?
            .ok_or_else(|| anyhow::anyhow!("eof"))?;
        assert_eq!(f.head["op"], "list");
        assert!(f.data.is_empty());
        let f = read_frame(&mut b)
            .await?
            .ok_or_else(|| anyhow::anyhow!("eof"))?;
        assert_eq!(&f.data[..], b"hi\r");
        let op: Op = serde_json::from_value(f.head)?;
        assert!(matches!(op, Op::Write { id } if id == "t"));
        assert!(read_frame(&mut b).await?.is_none());
        Ok(())
    }

    #[test]
    fn socket_names_are_safe() {
        let p = socket_path(std::path::Path::new("/h"), "0.1.0+g/x");
        assert_eq!(p, std::path::Path::new("/h/pty-0.1.0_g_x.sock"));
    }
}
