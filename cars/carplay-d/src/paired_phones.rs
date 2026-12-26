//! PairingStore save hook, following cars-app/stores.rs. Public controller records only.
use cars_airplay::PairingStore;
use std::{fs, io::{self, Write}, os::unix::fs::{DirBuilderExt, OpenOptionsExt},
          path::Path, sync::{Arc, atomic::{AtomicBool, Ordering}}};

fn save(dir: &Path, id: &str, key: &[u8]) -> io::Result<()> {
    if id.is_empty() || id.len() > 110 || key.len() != 32 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let name = hex::encode(id);
    let tmp = dir.join(format!(".{name}.{}", uuid::Uuid::new_v4()));
    let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
    let result = (|| {
        f.write_all(hex::encode(key).as_bytes())?;
        f.sync_all()?;
        fs::rename(&tmp, dir.join(name))?;
        fs::File::open(dir)?.sync_all()
    })();
    if result.is_err() { let _ = fs::remove_file(tmp); }
    result
}

pub fn load(data: &Path) -> io::Result<Arc<PairingStore>> {
    let dir = data.join("pairings");
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
    if !fs::symlink_metadata(&dir)?.is_dir() { return Err(io::ErrorKind::InvalidData.into()); }
    let enabled = Arc::new(AtomicBool::new(false));
    let ready = enabled.clone();
    let dest = dir.clone();
    let store = PairingStore::new(Some(Arc::new(move |id, key| {
        if ready.load(Ordering::Acquire) {
            match save(&dest, id, key) {
                Ok(()) => eprintln!("AirPlay: pairing saved"),
                Err(e) => eprintln!("AirPlay: pairing save failed ({})", e.kind()),
            }
        }
    })));
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() || entry.metadata()?.len() != 64 {continue;}
        let Ok(raw) = hex::decode(entry.file_name().as_encoded_bytes()) else {continue};
        let Ok(id) = String::from_utf8(raw) else {continue};
        if id.is_empty() || id.len() > 110 {continue;}
        if let Ok(key) = hex::decode(fs::read(entry.path())?) {
            if key.len() == 32 { store.save(&id, &key); }
        }
    }
    if !store.is_empty() { eprintln!("AirPlay: saved pairing loaded"); }
    enabled.store(true, Ordering::Release);
    Ok(Arc::new(store))
}
