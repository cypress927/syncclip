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
