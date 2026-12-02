use std::{
    cell::Cell,
    fmt,
    io::{BufReader, Read, Write},
};

use mc_store::db::{Result, StoreError};
use serde::{
    Serialize,
    de::{self, DeserializeOwned, DeserializeSeed, SeqAccess, Visitor},
};

const MAX_RECORD: usize = 32 * 1024 * 1024;

pub(super) fn malformed() -> StoreError {
    StoreError::Data("档案 JSON 内容不合法或有未知字段".into())
}

pub(super) fn io(_: std::io::Error) -> StoreError {
    StoreError::Data("无法读取档案临时文件".into())
}

pub(super) struct Budget<'a> {
    input: BufReader<std::fs::File>,
    remaining: &'a Cell<usize>,
}

impl<'a> Budget<'a> {
    pub fn new(file: std::fs::File, remaining: &'a Cell<usize>) -> Self {
        remaining.set(MAX_RECORD);
        Self {
            input: BufReader::new(file),
            remaining,
        }
    }
}

impl Read for Budget<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let allowed = buf.len().min(self.remaining.get());
        if allowed == 0 && !buf.is_empty() {
            return Err(std::io::Error::other(
                "archive JSON record exceeded its limit",
            ));
        }
        let read = self.input.read(&mut buf[..allowed])?;
        self.remaining.set(self.remaining.get() - read);
        Ok(read)
    }
}

pub(super) fn read_one<T: DeserializeOwned>(file: std::fs::File) -> Result<T> {
    let budget = Cell::new(0);
    serde_json::from_reader(Budget::new(file, &budget)).map_err(|_| malformed())
}

pub(super) struct Array<'a, F> {
    pub remaining: &'a Cell<usize>,
    pub item: F,
}

impl<'de, F> DeserializeSeed<'de> for Array<'_, F>
where
    F: FnMut(serde_json::Value) -> Result<()>,
{
    type Value = ();
    fn deserialize<D: de::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<(), D::Error> {
        deserializer.deserialize_seq(self)
    }
}

impl<'de, F> Visitor<'de> for Array<'_, F>
where
    F: FnMut(serde_json::Value) -> Result<()>,
{
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a bounded record array")
    }
    fn visit_seq<S: SeqAccess<'de>>(mut self, mut seq: S) -> std::result::Result<(), S::Error> {
        loop {
            self.remaining.set(MAX_RECORD);
            let Some(value) = seq.next_element()? else {
                return Ok(());
            };
            (self.item)(value).map_err(de::Error::custom)?;
        }
    }
}

pub(super) fn strict<T: DeserializeOwned + Serialize>(value: serde_json::Value) -> Result<T> {
    // Compare only shape, so optional fields that serde fills in may be omitted.
    fn known(source: &serde_json::Value, schema: &serde_json::Value) -> bool {
        use serde_json::Value;
        match (source, schema) {
            (Value::Object(src), Value::Object(dst)) => src
                .iter()
                .all(|(key, val)| dst.get(key).is_some_and(|item| known(val, item))),
            (Value::Array(src), Value::Array(dst)) => {
                src.len() == dst.len() && src.iter().zip(dst).all(|(a, b)| known(a, b))
            }
            _ => true,
        }
    }
    let typed: T = serde_json::from_value(value.clone()).map_err(|_| malformed())?;
    let schema = serde_json::to_value(&typed).map_err(|_| malformed())?;
    if !known(&value, &schema) {
        return Err(malformed());
    }
    Ok(typed)
}

pub(super) fn write_one(output: &mut impl Write, value: &impl Serialize) -> Result<()> {
    serde_json::to_writer(output, value).map_err(|_| malformed())
}

pub(super) struct ArrayWriter<'a, W> {
    output: &'a mut W,
    first: bool,
}

impl<'a, W: Write> ArrayWriter<'a, W> {
    pub fn new(output: &'a mut W) -> Result<Self> {
        output.write_all(b"[").map_err(io)?;
        Ok(Self {
            output,
            first: true,
        })
    }

    pub fn item(&mut self, value: &impl Serialize) -> Result<()> {
        if !self.first {
            self.output.write_all(b",").map_err(io)?;
        }
        self.first = false;
        write_one(self.output, value)
    }

    pub fn finish(self) -> Result<()> {
        self.output.write_all(b"]").map_err(io)
    }
}
