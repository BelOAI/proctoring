//! Private, write-only media handoff. The service never opens a participant
//! path. It receives bounded bytes and returns only state or a verified receipt.
use super::*;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use proctoring_contracts::{EvidenceRegistration, fmp4};
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    os::unix::{
        fs::{FileTypeExt, MetadataExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
};

const SEND: u8 = 0;
const QUEUED: u8 = 1;
const CONFIRMED: u8 = 2;
const REJECTED: u8 = 3;
const MAX_HEADER: usize = 8192;
const TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Offer {
    version: u8,
    api_base: String,
    session: Uuid,
    deadline: i64,
    token: String,
    registration: EvidenceRegistration,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Probe {
    check: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Handoff {
    Probe(Probe),
    Upload(Offer),
}

type Error = Box<dyn std::error::Error + Send + Sync>;

fn frame(stream: &mut UnixStream, value: &impl Serialize) -> io::Result<()> {
    let data = serde_json::to_vec(value).map_err(io::Error::other)?;
    if data.len() > MAX_HEADER {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    stream.write_all(&(data.len() as u32).to_be_bytes())?;
    stream.write_all(&data)
}
fn receive<T: DeserializeOwned>(stream: &mut UnixStream) -> io::Result<T> {
    let mut size = [0; 4];
    stream.read_exact(&mut size)?;
    let size = u32::from_be_bytes(size) as usize;
    if size > MAX_HEADER {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = vec![0; size];
    stream.read_exact(&mut bytes)?;
    serde_json::from_slice(&bytes).map_err(|_| io::ErrorKind::InvalidData.into())
}

pub(super) fn handoff(
    socket: &Path,
    segment: &FinalizedSegment,
    credential: &str,
    deadline: i64,
    api_base: &str,
) -> Result<Option<EvidenceReceipt>, UploadError> {
    let token = URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(
        [b"proctoring-transfer-v1:".as_slice(), credential.as_bytes()].concat(),
    ));
    let offer = Offer {
        version: 1,
        api_base: api_base.to_owned(),
        session: segment.session_id,
        deadline,
        token: format!("transfer.{token}"),
        registration: segment.registration.clone(),
    };
    let dir = fs::symlink_metadata(
        socket
            .parent()
            .ok_or_else(|| io::Error::other("missing socket directory"))?,
    )?;
    let endpoint = fs::symlink_metadata(socket)?;
    if !dir.is_dir()
        || dir.mode() & 0o022 != 0
        || !endpoint.file_type().is_socket()
        || dir.uid() != endpoint.uid()
        || endpoint.mode() & 0o007 != 0
    {
        return Err(UploadError::Protocol(
            "Untrusted managed transfer socket".into(),
        ));
    }
    let mut stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    frame(&mut stream, &offer)?;
    let mut code = [0];
    stream.read_exact(&mut code)?;
    if code[0] == SEND {
        let mut file = verify_local_segment(segment)?.take(segment.registration.size_bytes);
        if io::copy(&mut file, &mut stream)? != segment.registration.size_bytes {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
        }
        stream.read_exact(&mut code)?;
    }
    match code[0] {
        QUEUED => Ok(None),
        CONFIRMED => {
            let receipt = receive(&mut stream)?;
            validate_receipt(&receipt, segment)?;
            Ok(Some(receipt))
        }
        _ => Err(UploadError::Protocol(
            "Managed handoff rejected. Local evidence retained.".into(),
        )),
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}
fn open(root: &Path) -> Result<Connection, Error> {
    let db = Connection::open(root.join("transfers.sqlite3"))?;
    db.busy_timeout(Duration::from_secs(5))?;
    db.execute_batch(
        "PRAGMA synchronous=FULL; PRAGMA secure_delete=ON;
        CREATE TABLE IF NOT EXISTS transfers(
            id TEXT PRIMARY KEY,session TEXT NOT NULL,registration TEXT NOT NULL,
            credential TEXT,deadline INTEGER NOT NULL,size INTEGER NOT NULL,
            due INTEGER NOT NULL DEFAULT 0,attempts INTEGER NOT NULL DEFAULT 0,receipt TEXT
        );
        CREATE INDEX IF NOT EXISTS due_uploads ON transfers(due) WHERE credential IS NOT NULL;
        CREATE INDEX IF NOT EXISTS expiry ON transfers(deadline);",
    )?;
    Ok(db)
}

fn backlog(db: &Connection) -> rusqlite::Result<(u64, u64)> {
    db.query_row(
        "SELECT coalesce(sum(size),0),count(*) FROM transfers WHERE receipt IS NULL",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
}

fn accept(
    stream: &mut UnixStream,
    root: &Path,
    db: &Connection,
    quota: u64,
    api: &str,
) -> Result<(), Error> {
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    let offer = match receive(stream)? {
        Handoff::Upload(offer) => offer,
        Handoff::Probe(probe) => {
            if probe.check != api {
                return Err("wrong destination".into());
            }
            let (used, count) = backlog(db)?;
            if used >= quota || count >= 100_000 {
                return Err("queue full".into());
            }
            return Ok(frame(
                stream,
                &serde_json::json!({"version":env!("CARGO_PKG_VERSION")}),
            )?);
        }
    };
    let reg = &offer.registration;
    if offer.api_base != api
        || offer.version != 1
        || offer.deadline <= now()
        || offer.deadline > now() + 365 * 86400
        || reg.media_profile.as_deref() != Some(fmp4::PROFILE)
        || reg.source_id.len() > 128
        || reg.source_id.is_empty()
        || reg.started_at_ms < 1
        || reg.ended_at_ms <= reg.started_at_ms
        || reg.ended_at_ms - reg.started_at_ms > fmp4::MAX_OBJECT_DURATION_MS
        || !(1..=fmp4::MAX_OBJECT_BYTES as u64).contains(&reg.size_bytes)
        || !matches!(reg.content_type.as_str(), "video/mp4" | "audio/mp4")
        || !offer
            .token
            .strip_prefix("transfer.")
            .and_then(|t| URL_SAFE_NO_PAD.decode(t).ok())
            .is_some_and(|v| v.len() == 32)
    {
        return Err("invalid handoff".into());
    }
    // Bind every lookup to possession of the original session capability.
    let id = hex::encode(sha2::Sha256::digest(
        [
            offer.session.as_bytes().as_slice(),
            reg.object_id.as_bytes(),
            offer.token.as_bytes(),
        ]
        .concat(),
    ));
    let metadata = serde_json::to_string(reg)?;
    let prior = db
        .query_row(
            "SELECT registration,deadline,receipt,credential IS NULL FROM transfers WHERE id=?1",
            [&id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, bool>(3)?,
                ))
            },
        )
        .optional()?;
    if let Some((old, deadline, receipt, terminal)) = prior {
        if old != metadata || deadline != offer.deadline {
            return Err("conflicting handoff".into());
        }
        if let Some(receipt) = receipt {
            let receipt: EvidenceReceipt = serde_json::from_str(&receipt)?;
            stream.write_all(&[CONFIRMED])?;
            frame(stream, &receipt)?;
        } else {
            stream.write_all(&[if terminal { REJECTED } else { QUEUED }])?;
        }
        return Ok(());
    }
    let (used, count) = backlog(db)?;
    if used.saturating_add(reg.size_bytes) > quota || count >= 100_000 {
        return Err("queue capacity exceeded".into());
    }
    stream.write_all(&[SEND])?;
    // A single listener serializes imports. A crash before the database
    // commit has no acknowledgement and the same bytes can be offered again.
    let tmp = root.join("incoming.part");
    let path = root.join(format!("{id}.mp4"));
    let mut output = File::create(&tmp)?;
    let mut digest = sha2::Sha256::new();
    let mut remaining = reg.size_bytes;
    let mut buffer = [0u8; 65536];
    let start = Instant::now();
    while remaining > 0 {
        if start.elapsed() > TIMEOUT {
            return Err("handoff timeout".into());
        }
        let length = remaining.min(buffer.len() as u64) as usize;
        stream.read_exact(&mut buffer[..length])?;
        digest.update(&buffer[..length]);
        output.write_all(&buffer[..length])?;
        remaining -= length as u64;
    }
    if hex::encode(digest.finalize()) != reg.sha256 || offer.deadline <= now() {
        return Err("handoff failed verification".into());
    }
    output.sync_all()?;
    drop(output);
    fs::rename(tmp, &path)?;
    File::open(root)?.sync_all()?;
    db.execute("INSERT INTO transfers(id,session,registration,credential,deadline,size) VALUES(?1,?2,?3,?4,?5,?6)",
        params![id,offer.session.to_string(),metadata,offer.token,offer.deadline,reg.size_bytes])?;
    stream.write_all(&[QUEUED])?;
    Ok(())
}

fn transfer_one(db: &Connection, root: &Path, config: &UploadConfig) -> Result<bool, Error> {
    let expired = db
        .query_row(
            "SELECT id FROM transfers WHERE deadline<=?1 LIMIT 1",
            [now()],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    if let Some(id) = expired {
        remove_copy(&root.join(format!("{id}.mp4")))?;
        db.execute("DELETE FROM transfers WHERE id=?1", [id])?;
        return Ok(true);
    }
    let next = db
        .query_row(
            "SELECT id,session,registration,credential,deadline FROM transfers
        WHERE due<=?1 AND credential IS NOT NULL ORDER BY due,rowid LIMIT 1",
            [now()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            },
        )
        .optional()?;
    let Some((id, session, meta, token, deadline)) = next else {
        return Ok(false);
    };
    let segment = FinalizedSegment {
        session_id: session.parse()?,
        registration: serde_json::from_str(&meta)?,
        path: root.join(format!("{id}.mp4")),
    };
    let mut config = config.clone();
    config.operation_timeout = config.operation_timeout.min(Duration::from_secs(
        deadline.saturating_sub(now()).max(0) as u64,
    ));
    match upload_with_retries(&segment, &token, &config, None) {
        Ok(receipt) => {
            db.execute(
                "UPDATE transfers SET receipt=?2,credential=NULL WHERE id=?1",
                params![id, serde_json::to_string(&receipt)?],
            )?;
            remove_copy(&segment.path)?;
        }
        Err(UploadError::Status {
            status: 401 | 403 | 410,
            ..
        }) => {
            db.execute("UPDATE transfers SET credential=NULL WHERE id=?1", [id])?;
        }
        Err(_) => {
            db.execute("UPDATE transfers SET due=?2+min(300,2 << min(attempts,8)),attempts=attempts+1 WHERE id=?1",params![id,now()])?;
        }
    }
    Ok(true)
}
fn remove_copy(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

pub fn serve(root: PathBuf, socket: PathBuf, api: String, quota: u64) -> Result<(), Error> {
    let mut config = UploadConfig::new(api);
    validate_upload_config(&config)?;
    config.max_attempts = 1;
    let meta = fs::symlink_metadata(&root)?;
    if !meta.is_dir() || meta.mode() & 0o077 != 0 {
        return Err("state directory must be private".into());
    }
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(root.join("owner.lock"))?;
    lock.try_lock()?;
    let db = open(&root)?;
    // Never forward a queued credential or media to a replacement API.
    db.execute_batch("CREATE TABLE IF NOT EXISTS destination(singleton INTEGER PRIMARY KEY CHECK(singleton=1),api TEXT NOT NULL);")?;
    db.execute(
        "INSERT OR IGNORE INTO destination VALUES(1,?1)",
        [&config.api_base],
    )?;
    let pinned: String =
        db.query_row("SELECT api FROM destination WHERE singleton=1", [], |r| {
            r.get(0)
        })?;
    if pinned != config.api_base {
        return Err("state directory belongs to a different API".into());
    }

    remove_copy(&root.join("incoming.part"))?;
    for entry in fs::read_dir(&root)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|n| n.strip_suffix(".mp4"))
            .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        else {
            continue;
        };
        if !db.query_row(
            "SELECT EXISTS(SELECT 1 FROM transfers WHERE id=?1 AND receipt IS NULL)",
            [id],
            |r| r.get::<_, bool>(0),
        )? {
            remove_copy(&entry.path())?;
        }
    }
    if let Ok(meta) = fs::symlink_metadata(&socket) {
        if !meta.file_type().is_socket() {
            return Err("invalid socket path".into());
        }
        fs::remove_file(&socket)?;
    }
    let listener = UnixListener::bind(&socket)?;
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o660))?;
    let sender = open(&root)?;
    let storage = root.clone();
    thread::Builder::new()
        .name("managed-upload".into())
        .spawn(move || {
            loop {
                match transfer_one(&sender, &storage, &config) {
                    Ok(true) => continue,
                    Ok(false) => thread::sleep(Duration::from_secs(1)),
                    Err(_) => {
                        eprintln!("managed queue unavailable");
                        thread::sleep(Duration::from_secs(5));
                    }
                }
            }
        })?;
    for incoming in listener.incoming() {
        let mut stream = incoming?;
        if accept(&mut stream, &root, &db, quota, &pinned).is_err() {
            let _ = remove_copy(&root.join("incoming.part"));
            let _ = stream.write_all(&[REJECTED]);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verified_receipt_is_required_after_a_durable_handoff() {
        let session = Uuid::new_v4();
        let object = Uuid::new_v4();
        let root = std::env::temp_dir().join(format!("pt-{}", &session.simple().to_string()[..10]));
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let mut store =
            Journal::open_with_media_root(root.join("journal"), root.join("media")).unwrap();
        let deadline = now() + 3600;
        store.admit(session, deadline - 60, deadline).unwrap();
        let bytes = include_bytes!("../../../contracts/tests/fixtures/fmp4-audio.mp4");
        let media = store
            .finalize_segment(
                session,
                object,
                "microphone:0",
                0,
                1000,
                2000,
                "audio/mp4",
                &bytes[..],
            )
            .unwrap();
        let journal = Mutex::new(store);
        let socket = root.join("handoff");
        let listener = UnixListener::bind(&socket).unwrap();
        fs::set_permissions(&socket, fs::Permissions::from_mode(0o660)).unwrap();
        let mut config = UploadConfig::new("https://api.example/v1");
        config.managed_socket = Some(socket.clone());
        thread::scope(|scope| {
            let service = scope.spawn(|| {
                let (mut client, _) = listener.accept().unwrap();
                accept(
                    &mut client,
                    &root,
                    &open(&root).unwrap(),
                    1 << 24,
                    &config.api_base,
                )
                .unwrap();
            });
            let result = upload_next_ready(&journal, session, "credential", &config)
                .unwrap()
                .unwrap();
            assert_eq!(result.queued, [object]);
            assert!(result.failed.is_empty() && result.confirmed.is_empty());
            service.join().unwrap();
        });
        assert!(media.path.is_file());
        assert!(
            upload_next_ready(&journal, session, "credential", &config)
                .unwrap()
                .is_none()
        );
        for valid in [false, true] {
            let receipt = EvidenceReceipt {
                object_id: object,
                state: EvidenceState::Verified,
                size_bytes: bytes.len() as u64,
                sha256: if valid {
                    media.registration.sha256.clone()
                } else {
                    "0".repeat(64)
                },
                integrity_verification:
                    proctoring_contracts::EvidenceIntegrityVerification::direct_provider_sha256(
                        "fixture",
                    ),
                verified_at: Some(now()),
                media_validation_status: "pending".into(),
                review_status: "pending".into(),
            };
            open(&root)
                .unwrap()
                .execute(
                    "UPDATE transfers SET receipt=?1,credential=NULL",
                    [serde_json::to_string(&receipt).unwrap()],
                )
                .unwrap();
            thread::scope(|scope| {
                let service = scope.spawn(|| {
                    let (mut client, _) = listener.accept().unwrap();
                    accept(
                        &mut client,
                        &root,
                        &open(&root).unwrap(),
                        1 << 24,
                        &config.api_base,
                    )
                    .unwrap();
                });
                let result = handoff(&socket, &media, "credential", deadline, &config.api_base);
                assert_eq!(matches!(result, Ok(Some(_))), valid);
                service.join().unwrap();
            });
            assert!(media.path.is_file());
        }
        drop(listener);
        drop(journal);
        fs::remove_dir_all(root).unwrap();
    }
}
