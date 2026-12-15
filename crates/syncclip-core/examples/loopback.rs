//! Local transport smoke test. Only generated data crosses the loopback socket.
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, Read as _, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::time::Duration;
use syncclip_core::cache::Cache;
use syncclip_core::transfers::{Access, Clear, FileVersion, State, Transfers};

fn main() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let payload: Vec<u8> = (0..1024 * 1024).map(|i| (i % 251) as u8).collect();
    let file = FileVersion {
        digest: Sha256::digest(&payload).into(),
        size: payload.len() as u64,
    };
    let mut jobs = Transfers::new(Cache::open(temp.path().join("Files"))?);
    let mut action = jobs.request(file)?;
    let mut sent = 0;
    let mut buffer = [0; 8192];

    // The sender deliberately closes the first connection halfway through.
    // This fixture is not the production pairing or file protocol.
    for end in [payload.len() / 2, payload.len()] {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let mut receiver = TcpStream::connect(listener.local_addr()?)?;
        let (mut sender, addr) = listener.accept()?;
        assert_eq!(addr, receiver.local_addr()?);
        let timeout = Some(Duration::from_secs(5));
        receiver.set_read_timeout(timeout)?;
        sender.set_write_timeout(timeout)?;
        let Access::Read(start) = action else {
            panic!("missing read")
        };
        assert_eq!(start.offset(), sent as u64);
        assert_eq!(jobs.request(file)?, Access::Pending(State::Running));
        while sent < end {
            let Access::Read(read) = action else {
                panic!("unexpected transfer state")
            };
            let next = (sent + buffer.len()).min(end);
            let part = &mut buffer[..next - sent];
            sender.write_all(&payload[sent..next])?;
            receiver.read_exact(part)?;
            action = jobs.receive(read, part)?;
            sent = next;
        }
        sender.shutdown(Shutdown::Write)?;
        assert_eq!(receiver.read(&mut buffer)?, 0);
        if let Access::Read(interrupted) = action {
            jobs.disconnected(interrupted)?;
            assert_eq!(jobs.status(file)?, (State::WaitingForSource, sent as u64));
            jobs.pause(file)?;
            assert_eq!(jobs.reconnected(file)?, Access::Pending(State::Paused));
            assert_eq!(jobs.request(file)?, Access::Pending(State::Paused));
            action = jobs.resume(file)?;
            println!("连接已中断。手动暂停期间保持暂停，恢复偏移为 {sent} 字节。");
        }
    }
    let Access::Local(blob) = action else {
        panic!("cache incomplete")
    };
    println!("共传输 {sent} 字节，SHA-256 校验通过。");

    // No sockets remain. Make two independent copies from the same cache.
    let outputs = ["桌面副本.bin", "文档副本.bin"].map(|name| temp.path().join(name));
    for path in &outputs {
        assert_eq!(jobs.request(file)?, Access::Local(blob.clone()));
        fs::copy(&blob, path)?;
    }
    jobs.clear(Clear::CancelJobs)?;
    assert!(!blob.exists());
    for path in outputs {
        assert_eq!(fs::read(path)?, payload);
    }
    println!("来源离线后输出两份副本。清空缓存后，两份副本仍完整。");
    Ok(())
}
