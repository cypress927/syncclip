//! Exercise the real LAN transport, history and OLE stream without posting
//! anything to the user's desktop or clipboard.
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use syncclip_core::{
    session::Session,
    transfers::{Control, FileVersion},
};
use syncclip_windows::{VirtualFileFormats, transfer_objects};
use windows::Win32::System::{Com::FORMATETC, Ole::ReleaseStgMedium};

// Exercise both devices' real event loops and storage without touching the
// desktop clipboard. A sequence marks automatic writes, None marks user copies.
#[derive(Default)]
struct TestClipboard(Vec<(Output, Option<u32>)>);
impl ClipboardTarget for TestClipboard {
    fn sequence(&self) -> u32 {
        23
    }
    fn write(&mut self, output: Output, expected: Option<u32>) -> io::Result<()> {
        self.0.push((output, expected));
        Ok(())
    }
    fn cancel_auto_writes(&mut self) {}
    fn clear(&self) -> io::Result<()> {
        panic!("a mode change must never clear the clipboard")
    }
    fn shutdown(&self) -> io::Result<()> {
        Ok(())
    }
}

type Device = Engine<TestClipboard>;
fn device(root: &Path, name: &str) -> io::Result<(Device, Sender<ClipEvent>)> {
    let dir = root.join(name);
    let sources = Sources::default();
    let serve = sources.clone();
    let network = Network::start_loopback(&dir.join("network"), name.into(), move |g, k, p, b| {
        serve.read(g, k, p, b)
    })?;
    let (tx, rx) = mpsc::channel();
    let cache = dir.join("Files");
    let app = Engine::with_services(dir, cache, sources, network, (TestClipboard::default(), rx))?;
    Ok((app, tx))
}

fn until(
    a: &mut Device,
    b: &mut Device,
    done: impl Fn(&Device, &Device) -> bool,
) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(12);
    while !done(a, b) {
        a.poll()?;
        b.poll()?;
        assert!(
            Instant::now() < deadline,
            "device events timed out: {:?} {:?}",
            a.view.notice,
            b.view.notice
        );
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

#[test]
fn manual_and_auto_devices_both_share_but_only_auto_applies_live_records() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let (mut a, local_a) = device(root.path(), "A")?;
    let (mut b, local_b) = device(root.path(), "B")?;
    assert!(!a.view.auto_apply && !b.view.auto_apply);
    a.action(Action::SetAutoApply(true))?;
    let origin = a.net.snapshot();
    b.action(Action::Join(format!(
        "{}@127.0.0.1:{}",
        origin.code, origin.port
    )))?;
    until(&mut a, &mut b, |a, _| a.view.invitation.is_some())?;
    let token = a.view.invitation.as_ref().unwrap().id.clone();
    a.action(Action::Decide(token, true))?;
    until(&mut a, &mut b, |a, b| {
        b.view.group == a.view.group
            && [a, b]
                .iter()
                .all(|d| d.net.snapshot().members.iter().any(|p| p.online))
    })?;

    // B has never enabled automatic writes, yet its local copy reaches A.
    local_b
        .send(ClipEvent::Captured(Content::Text("来自 B".into())))
        .unwrap();
    until(&mut a, &mut b, |a, _| !a.entries.is_empty())?;
    assert!(
        matches!(&a.clip.0[..], [(Output::Content(Content::Text(s)), Some(23))] if s == "来自 B")
    );
    assert_eq!(a.entries[0].view.id, b.entries[0].view.id);
    assert!(b.entries[0].view.local && !a.entries[0].view.local);

    // Let the manual receiver have no recent-copy guard to mask a faulty toggle.
    b.last_local = None;
    local_a
        .send(ClipEvent::Captured(Content::Text("来自 A".into())))
        .unwrap();
    until(&mut a, &mut b, |_, b| b.entries.len() == 2)?;
    assert!(b.clip.0.is_empty());
    let id = b
        .entries
        .iter()
        .find(|e| !e.record.local)
        .unwrap()
        .view
        .id
        .clone();
    b.action(Action::Copy(id, None))?;
    assert!(matches!(&b.clip.0[..], [(Output::Content(Content::Text(s)), None)] if s == "来自 A"));

    // Prepare a file in automatic mode, then switch off before publishing it.
    let path = root.path().join("测试.bin");
    fs::write(&path, b"shared bytes")?;
    a.queue(Content::Files(vec![path]))?;
    a.action(Action::SetAutoApply(false))?;
    until(&mut a, &mut b, |_, b| b.entries.len() == 3)?;
    assert_eq!(b.clip.0.len(), 1);
    let file = b.entries.iter().find(|e| !e.view.files.is_empty()).unwrap();
    let file_id = file.view.id.clone();
    let key = file.view.files[0].digest;
    assert_eq!(b.jobs.inspect(&key)?.0.state, State::Remote);
    b.action(Action::Copy(file_id, None))?;
    assert!(matches!(b.clip.0.last(), Some((Output::Virtual(_), None))));
    assert_eq!(b.jobs.inspect(&key)?.0.state, State::Remote);
    assert_eq!(a.history.load()?.0.len(), 3);
    assert_eq!(b.history.load()?.0.len(), 3);
    a.stop();
    b.stop();
    Ok(())
}

#[test]
fn toggling_and_restarting_never_replays_history_or_offline_records() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let (mut app, _) = device(root.path(), "接收端")?;
    let group = app.view.group.clone();
    let deliver = |app: &mut Device, text: &str, live| {
        app.receive(LanEvent::Record {
            group: group.clone(),
            name: "对端".into(),
            source: "peer".into(),
            data: Message::prepare(Content::Text(text.into()), 1)?
                .0
                .encode()?,
            live,
        })
    };
    deliver(&mut app, "手动模式收到", true)?;
    app.action(Action::SetAutoApply(true))?;
    deliver(&mut app, "离线补齐", false)?;
    assert!(app.clip.0.is_empty());
    app.stop();
    drop(app);
    let (mut app, _) = device(root.path(), "接收端")?;
    assert!(app.view.auto_apply);
    assert_eq!(app.entries.len(), 2);
    assert!(app.clip.0.is_empty());
    deliver(&mut app, "新内容", true)?;
    app.action(Action::SetAutoApply(false))?;
    deliver(&mut app, "只进记录", true)?;
    assert_eq!(app.entries.len(), 4);
    assert!(
        matches!(&app.clip.0[..], [(Output::Content(Content::Text(s)), Some(23))] if s == "新内容")
    );
    app.stop();
    Ok(())
}

#[test]
fn full_text_and_png_roundtrip_preserves_output_type() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (network, _) = Network::start_loopback(dir.path(), "本机".into(), |_, _, _, _| {
        panic!("text or PNG must never start a pull")
    })?;
    let group = network.snapshot().group;
    let mut jobs = Jobs::new(dir.path().join("Files"), network.clone(), group.clone());
    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgba8(320, 200)
        .write_to(&mut png, image::ImageFormat::Png)
        .map_err(io::Error::other)?;
    let content = [
        Content::Text("  第一行\r\n\t第二行🖼 ".into()),
        Content::Image(png.into_inner()),
    ];
    for original in content {
        let (message, _) = Message::prepare(original.clone(), 1234)?;
        let decoded = Message::decode(&message.encode()?)?;
        let entry = Entry::new(Record {
            source: "a".into(),
            name: "桌面".into(),
            group: group.clone(),
            origins: vec![],
            local: false,
            message: decoded,
        })?;
        if matches!(original, Content::Text(_)) {
            let Output::Content(Content::Text(part)) =
                output(&entry, &mut jobs, Some("第二行".into()))?
            else {
                panic!("missing selection")
            };
            assert_eq!(part, "第二行");
        } else {
            use image::GenericImageView;
            let thumb = image::load_from_memory(entry.view.image.as_ref().unwrap())
                .map_err(io::Error::other)?;
            let (w, h) = thumb.dimensions();
            assert!(w <= 180 && h <= 120);
        }
        let Output::Content(actual) = output(&entry, &mut jobs, None)? else {
            panic!("wrong format")
        };
        assert_eq!(actual, original);
    }
    Ok(())
}

#[test]
fn paired_metadata_to_ole_stream_to_offline_cached_copy() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let from = root.path().join("sender");
    let to = root.path().join("receiver");
    let cache = to.join("Files");
    fs::create_dir_all(&from)?;
    let path = from.join("范例.bin");
    let bytes: Vec<u8> = (0..(768 * 1024 + 31)).map(|i| (i % 241) as u8).collect();
    fs::write(&path, &bytes)?;
    let shared = Sources::default();
    let service = shared.clone();
    let fetched = Arc::new(AtomicUsize::new(0));
    let meter = fetched.clone();
    let (a, inbox) = Network::start_loopback(
        &from.join("lan"),
        "台式机".into(),
        move |group, key, offset, buf| {
            service.read(group, key, offset, buf)?;
            meter.fetch_add(buf.len(), Ordering::Relaxed);
            Ok(())
        },
    )?;
    let (b, receive) =
        Network::start_loopback(&to.join("lan"), "笔记本".into(), |_, _, _, _| {
            Err(io::ErrorKind::NotFound.into())
        })?;
    let origin = a.snapshot();
    let wait = Duration::from_secs(16);
    b.join(&format!("{}@127.0.0.1:{}", origin.code, origin.port))?;
    let LanEvent::Verifying { verify, .. } = receive.recv_timeout(wait).unwrap() else {
        panic!("receiving device did not enter verification")
    };
    let LanEvent::Invitation {
        token,
        verify: challenge,
        ..
    } = inbox.recv_timeout(wait).unwrap()
    else {
        panic!("missing invitation")
    };
    assert_eq!(challenge, verify);
    a.approve(token, true)?;
    assert!(matches!(receive.recv_timeout(wait), Ok(LanEvent::Joined)));
    let until = Instant::now() + wait;
    while !a.snapshot().members.iter().any(|p| p.online) {
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(20));
    }
    let (message, origins) = Message::prepare(Content::Files(vec![path.clone()]), 42)?;
    let packet = message.encode()?;
    assert!(packet.len() < 512);
    let local = Record {
        source: origin.id,
        group: origin.group.clone(),
        name: origin.name,
        local: true,
        message,
        origins,
    };
    shared.add(&local);
    a.send_to_group(&origin.group, packet)?;
    let LanEvent::Record {
        data,
        source,
        group,
        name,
        ..
    } = receive.recv_timeout(wait).unwrap()
    else {
        panic!("missing metadata")
    };
    let incoming = Record {
        group,
        source,
        name,
        local: false,
        origins: vec![],
        message: Message::decode(&data)?,
    };
    let history = History::open(&to)?;
    history.save(&incoming)?;
    let mut jobs = Jobs::new(cache.clone(), b.clone(), origin.group.clone());
    let info = &incoming.message.files()[0];
    let digest = info.digest;
    jobs.register(info, &incoming.source, &incoming.group)?;
    let entry = Entry::new(incoming)?;
    let Output::Virtual(files) = output(&entry, &mut jobs, None)? else {
        panic!("uncached copy must be a reference")
    };
    let object = transfer_objects(files)?;
    let fmt = VirtualFileFormats::register()?.formats()[1];
    let format = FORMATETC {
        cfFormat: fmt.cfFormat,
        dwAspect: fmt.dwAspect,
        lindex: fmt.lindex,
        tymed: fmt.tymed,
        ..Default::default()
    };
    // SAFETY: use the descriptor advertised by our object, clone its stream,
    // release the medium exactly once and read into an allocated output buffer.
    let stream = unsafe {
        let mut medium = object.GetData(&format)?;
        let stream = medium.u.pstm.as_ref().unwrap().clone();
        ReleaseStgMedium(&mut medium);
        stream
    };
    assert_eq!(fetched.load(Ordering::Relaxed), 0);
    let mut buf = vec![0; bytes.len()];
    let mut count = 0;
    // SAFETY: the output buffer is large enough for both reads.
    unsafe {
        stream
            .Read(buf.as_mut_ptr().cast(), 65536, Some(&mut count))
            .ok()?;
    }
    assert_eq!(count, 65536);
    jobs.control(&digest, Control::Pause)?;
    jobs.control(&digest, Control::Pull)?;
    let (p, _) = jobs.inspect(&digest)?;
    assert_eq!((p.done, p.state), (65536, State::Paused));
    jobs.control(&digest, Control::Resume)?;
    let rest = &mut buf[65536..];
    // SAFETY: the remaining length fits in u32.
    unsafe {
        stream
            .Read(
                rest.as_mut_ptr().cast(),
                rest.len() as u32,
                Some(&mut count),
            )
            .ok()?;
    }
    assert_eq!(buf, bytes);
    assert_eq!(fetched.load(Ordering::Relaxed), bytes.len());
    assert!(jobs.tick()?.is_empty());
    a.shutdown();
    assert!(jobs.ready(&digest));
    jobs.local(&entry.record.message.files()[0])?;
    let Output::Content(Content::Files(paths)) = output(&entry, &mut jobs, None)? else {
        panic!("cached copy must use a local path")
    };
    assert_eq!(paths[0].file_name().unwrap(), "范例.bin");
    let pasted = to.join("delivered.bin");
    fs::copy(&paths[0], &pasted)?;
    drop(jobs);
    let mut jobs = Jobs::new(cache, b.clone(), origin.group);
    let (records, broken) = history.load()?;
    assert_eq!((records.len(), broken), (1, 0));
    let restored = Entry::new(records.into_iter().next().unwrap())?;
    let file = &restored.record.message.files()[0];
    jobs.register(file, &restored.record.source, &restored.record.group)?;
    let Output::Content(Content::Files(paths)) = output(&restored, &mut jobs, None)? else {
        panic!("persistent cache unavailable")
    };
    assert_eq!(fs::read(&paths[0])?, bytes);
    jobs.remove_link(file)?;
    jobs.retain(&[])?;
    history.forget(&restored.record)?;
    assert!(!paths[0].exists());
    assert!(history.load()?.0.is_empty());
    assert_eq!(fs::read(path)?, bytes);
    assert_eq!(fs::read(pasted)?, bytes);
    assert_eq!(fetched.load(Ordering::Relaxed), bytes.len());
    b.shutdown();
    Ok(())
}

#[test]
fn normal_shutdown_preserves_a_paused_prefix_for_the_next_process() -> io::Result<()> {
    use sha2::{Digest as _, Sha256};
    let dir = tempfile::tempdir()?;
    let data = b"partial data";
    let version = FileVersion {
        size: data.len() as u64,
        digest: Sha256::digest(data).into(),
    };
    let source = move |offset: u64, out: &mut [u8]| {
        out.copy_from_slice(&data[offset as usize..offset as usize + out.len()]);
        Ok(())
    };
    let old = Session::new(Cache::open(&dir)?, version, source);
    old.read_at(0, &mut [0; 7])?;
    old.control(Control::Pause)?;
    old.suspend();
    drop(old);
    let next = Session::new(Cache::open(&dir)?, version, source);
    next.control(Control::Pull)?;
    next.control(Control::Pause)?;
    assert_eq!(next.progress()?.done, 7);
    assert_eq!(next.progress()?.state, State::Paused);
    next.control(Control::Resume)?;
    let mut bytes = [0; 12];
    next.read_at(0, &mut bytes)?;
    assert_eq!(&bytes, data);
    Ok(())
}

#[test]
fn wire_never_grants_access_to_a_sender_path_or_another_group() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let file = root.path().join("a.txt");
    fs::write(&file, b"sample")?;
    let (message, origins) = Message::prepare(Content::Files(vec![file.clone()]), 123)?;
    let bytes = message.encode()?;
    let folder = root.path().to_string_lossy();
    assert!(
        !bytes
            .windows(folder.len())
            .any(|part| part == folder.as_bytes())
    );
    let mut invalid = Message::decode(&bytes)?;
    if let Body::Files(f) = &mut invalid.body {
        f[0].name = r"..\escape.txt".to_owned();
    }
    assert!(Message::decode(&invalid.encode()?).is_err());
    let key = message.files()[0].digest;
    let sources = Sources::default();
    sources.add(&Record {
        source: "self".into(),
        name: "A".into(),
        message,
        origins,
        local: true,
        group: "one".into(),
    });
    assert!(sources.read("two", key, 0, &mut [0; 6]).is_err());
    sources.read("one", key, 0, &mut [0; 6])?;
    fs::write(&file, b"changed")?;
    assert!(sources.read("one", key, 0, &mut [0; 6]).is_err());
    Ok(())
}
