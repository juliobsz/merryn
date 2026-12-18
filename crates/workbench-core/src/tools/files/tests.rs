use super::*;

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("wb-files-{:032x}", rand::random::<u128>()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn import_preview_reopen_rename_and_delete() -> io::Result<()> {
    let dir = Temp::new();
    let source = dir.0.join("original");
    let bytes = b"abc\r\n\n\xff\nend\r";
    fs::write(&source, bytes)?;
    let manager = FileManager::new(&dir.0)?;
    let info = manager.import(&source, "a.txt")?;
    assert_eq!(info.lines, 4);
    assert_eq!(info.size, bytes.len() as u64);
    assert_eq!(manager.preview(&info.id, 4)?, b"abc\r");
    let loaded = FileManager::new(&dir.0)?;
    assert_eq!(loaded.list()?.last(), Some(&info));
    let id = loaded.rename(&info.id, "z.txt")?;
    assert!(manager.info(&info.id).is_err());
    let lines = manager.lines(&id)?.collect::<io::Result<Vec<_>>>()?;
    assert_eq!(
        lines,
        [b"abc".to_vec(), vec![], vec![255], b"end\r".to_vec()]
    );
    manager.delete(&id)?;
    assert!(manager.preview(&id, 1).is_err());
    assert_eq!(fs::read(source)?, bytes);
    Ok(())
}

#[test]
fn count_matches_line_stream_at_buffer_boundaries() -> io::Result<()> {
    let dir = Temp::new();
    let m = FileManager::new(&dir.0)?;
    for (i, data) in [
        vec![],
        vec![b'\n'],
        vec![b'\r'],
        vec![b'\n'; 8193],
        vec![0; 65537],
    ]
    .into_iter()
    .enumerate()
    {
        let info = m.import_reader(&data[..], &i.to_string())?;
        let lines = m.lines(&info.id)?.collect::<io::Result<Vec<_>>>()?;
        assert_eq!(info.lines, lines.len() as u64);
        assert_eq!(info.size, data.len() as u64);
        assert!(m.preview(&info.id, 0)?.is_empty());
    }
    Ok(())
}

#[test]
fn failed_copy_and_collisions_leave_no_partial_files() -> io::Result<()> {
    struct Broken;
    impl Read for Broken {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("broken input"))
        }
    }
    let dir = Temp::new();
    let m = FileManager::new(&dir.0)?;
    let a = m.import_reader(&b"first"[..], "a")?;
    let b = m.import_reader(&b"second"[..], "b")?;
    assert!(
        m.import_reader((&b"partial"[..]).chain(Broken), "c")
            .is_err()
    );
    assert!(m.import_reader(&b"overwrite"[..], "a").is_err());
    assert!(m.rename(&a.id, "b").is_err());
    assert_eq!(fs::read_dir(&m.root)?.count(), 2);
    assert_eq!(m.preview(&a.id, 12)?, b"first");
    assert_eq!(m.preview(&b.id, 12)?, b"second");
    Ok(())
}

#[test]
fn rejects_paths_and_reserved_names_even_after_deserialization() -> io::Result<()> {
    let dir = Temp::new();
    let m = FileManager::new(&dir.0)?;
    for name in [
        "",
        ".",
        "..",
        ".import-1",
        "../x",
        "/tmp/file",
        "a\\b",
        "a:b",
        "a\0",
        "CON.txt",
        "LPT1",
        "nul. ",
        "x.",
    ] {
        let id = FileId::Imported(name.to_owned());
        assert_eq!(m.info(&id).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert!(m.import_reader(io::empty(), name).is_err());
        assert!(m.delete(&id).is_err());
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn symlink_entries_are_never_followed() -> io::Result<()> {
    use std::os::unix::fs::symlink;
    let dir = Temp::new();
    let m = FileManager::new(&dir.0)?;
    let external = dir.0.join("external");
    fs::write(&external, b"private")?;
    symlink(&external, m.root.join("link"))?;
    let id = FileId::Imported("link".into());
    assert!(m.info(&id).is_err());
    assert!(m.rename(&id, "moved").is_err());
    assert!(m.delete(&id).is_err());
    assert!(m.import_reader(io::empty(), "link").is_err());
    assert_eq!(m.list()?.len(), Builtin::ALL.len());
    assert_eq!(fs::read(external)?, b"private");
    Ok(())
}

#[test]
fn builtins_are_immutable_and_metadata_round_trips() -> io::Result<()> {
    let dir = Temp::new();
    let m = FileManager::new(&dir.0)?;
    for info in m.list()? {
        assert!(info.lines >= 40);
        assert_eq!(m.lines(&info.id)?.count() as u64, info.lines);
        assert_eq!(m.preview(&info.id, 10000)?.len() as u64, info.size);
        assert!(m.rename(&info.id, "custom").is_err());
        assert!(m.delete(&info.id).is_err());
        assert_eq!(
            serde_json::from_slice::<FileInfo>(&serde_json::to_vec(&info)?)?,
            info
        );
    }
    Ok(())
}
