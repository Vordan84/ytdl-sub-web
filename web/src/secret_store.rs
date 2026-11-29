use std::{fs, io, os::unix::fs::OpenOptionsExt, path::Path};

use ring::{
    aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey},
    rand::{SecureRandom, SystemRandom},
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

pub(crate) const DATABASE: &str = "secrets.sqlite3";
const CHECK_NAME: &str = "__key_check";
const CHECK_VALUE: &[u8] = b"ytdl-sub-web secret store";
const AAD_PREFIX: &str = "ytdl-sub-web/secret-store/v1/";

pub(crate) struct SecretStore {
    database: Connection,
    key: LessSafeKey,
}

impl SecretStore {
    pub fn open(directory: &Path, key_file: &Path) -> io::Result<Self> {
        let key = read_key(key_file)?;
        let database_path = directory.join(DATABASE);
        let file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&database_path)?;
        drop(file);
        let mut database = Connection::open(database_path).map_err(io::Error::other)?;
        let transaction = database
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(io::Error::other)?;
        transaction
            .execute_batch(
                "
            CREATE TABLE IF NOT EXISTS secrets (
                name TEXT PRIMARY KEY,
                nonce BLOB NOT NULL CHECK (length(nonce) = 12),
                ciphertext BLOB NOT NULL
            );
        ",
            )
            .map_err(io::Error::other)?;
        match read(&transaction, &key, CHECK_NAME)? {
            Some(check) if check == CHECK_VALUE => {}
            Some(_) => return Err(unreadable()),
            None => {
                let count: i64 = transaction
                    .query_row("SELECT count(*) FROM secrets", [], |r| r.get(0))
                    .map_err(io::Error::other)?;
                if count != 0 {
                    return Err(unreadable());
                }
                write(&transaction, &key, CHECK_NAME, CHECK_VALUE, false)?;
            }
        }
        transaction.commit().map_err(io::Error::other)?;
        Ok(Self { database, key })
    }

    pub fn attach(directory: &Path, key_file: &Path) -> io::Result<Self> {
        let key = read_key(key_file)?;
        let database = Connection::open_with_flags(
            directory.join(DATABASE),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
        )
        .map_err(io::Error::other)?;
        match read(&database, &key, CHECK_NAME)? {
            Some(check) if check == CHECK_VALUE => Ok(Self { database, key }),
            _ => Err(unreadable()),
        }
    }

    pub fn load(&self, name: &str) -> io::Result<Option<String>> {
        validate_name(name)?;
        read(&self.database, &self.key, name)?
            .map(|value| String::from_utf8(value).map_err(|_| unreadable()))
            .transpose()
    }

    pub fn save(&self, name: &str, value: &str) -> io::Result<()> {
        validate_name(name)?;
        write(&self.database, &self.key, name, value.as_bytes(), true)
    }

    pub fn save_if_absent(&self, name: &str, value: &str) -> io::Result<()> {
        validate_name(name)?;
        write(&self.database, &self.key, name, value.as_bytes(), false)
    }

    pub fn clear(&self, name: &str) -> io::Result<()> {
        validate_name(name)?;
        self.database
            .execute("DELETE FROM secrets WHERE name = ?", [name])
            .map_err(io::Error::other)?;
        Ok(())
    }
}

fn validate_name(name: &str) -> io::Result<()> {
    if name.is_empty() || name == CHECK_NAME {
        return Err(io::Error::other("Invalid secret name"));
    }
    Ok(())
}

fn read_key(path: &Path) -> io::Result<LessSafeKey> {
    let encoded = fs::read_to_string(path).map_err(|error| {
        io::Error::new(
            error.kind(),
            "Could not read the secret store master key file",
        )
    })?;
    let encoded = encoded.trim().as_bytes();
    let invalid = || io::Error::other("The master key file must contain 64 hexadecimal characters");
    if encoded.len() != 64 || !encoded.iter().all(u8::is_ascii_hexdigit) {
        return Err(invalid());
    }
    let mut bytes = [0u8; 32];
    for (byte, pair) in bytes.iter_mut().zip(encoded.chunks_exact(2)) {
        let pair = std::str::from_utf8(pair).map_err(|_| invalid())?;
        *byte = u8::from_str_radix(pair, 16).map_err(|_| invalid())?;
    }
    UnboundKey::new(&AES_256_GCM, &bytes)
        .map(LessSafeKey::new)
        .map_err(|_| invalid())
}

fn read(database: &Connection, key: &LessSafeKey, name: &str) -> io::Result<Option<Vec<u8>>> {
    let row: Option<(Vec<u8>, Vec<u8>)> = database
        .query_row(
            "SELECT nonce, ciphertext FROM secrets WHERE name = ?",
            [name],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(io::Error::other)?;
    let Some((nonce, mut data)) = row else {
        return Ok(None);
    };
    let nonce = Nonce::try_assume_unique_for_key(&nonce).map_err(|_| unreadable())?;
    let aad = format!("{AAD_PREFIX}{name}");
    let length = key
        .open_in_place(nonce, Aad::from(aad.as_bytes()), &mut data)
        .map_err(|_| unreadable())?
        .len();
    data.truncate(length);
    Ok(Some(data))
}

fn write(
    database: &Connection,
    key: &LessSafeKey,
    name: &str,
    value: &[u8],
    replace: bool,
) -> io::Result<()> {
    let mut nonce = [0u8; NONCE_LEN];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| io::Error::other("Secret encryption could not obtain randomness"))?;
    let mut data = value.to_vec();
    let aad = format!("{AAD_PREFIX}{name}");
    key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce),
        Aad::from(aad.as_bytes()),
        &mut data,
    )
    .map_err(|_| io::Error::other("Secret encryption failed"))?;
    let sql = if replace {
        "INSERT INTO secrets (name, nonce, ciphertext) VALUES (?, ?, ?)
         ON CONFLICT(name) DO UPDATE SET nonce = excluded.nonce, ciphertext = excluded.ciphertext"
    } else {
        "INSERT OR IGNORE INTO secrets (name, nonce, ciphertext) VALUES (?, ?, ?)"
    };
    database
        .execute(sql, params![name, &nonce[..], data])
        .map_err(io::Error::other)?;
    Ok(())
}

fn unreadable() -> io::Error {
    io::Error::other("Could not decrypt the secret store. Check the master key and database.")
}
