use std::{collections::HashMap, hash::Hash};

use anyhow::{anyhow, Result};
use byteorder::{ByteOrder, LittleEndian as LE};
use chrono::{DateTime, TimeZone, Utc};
use serde_json::{Number, Value};
use tap::TapFallible;
use uuid::Uuid;

pub trait BinaryData: Sized {
    fn read_binary(r: &mut BinaryReader<'_>) -> Result<Self>;
    fn write_binary(&self, w: &mut BinaryWriter<'_>) -> Result<()>;
}

pub struct BinaryReader<'a>(&'a [u8], usize);

impl<'a> BinaryReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self(data, 0)
    }

    pub fn array<T: BinaryData>(&mut self) -> Result<Vec<T>> {
        (0..self.uleb()?).map(|_| self.read()).collect()
    }

    pub fn byte(&mut self) -> Result<u8> {
        self.0
            .get(self.1)
            .ok_or_else(|| anyhow!("unexpected EOF"))
            .tap_ok(|_| self.1 += 1)
            .copied()
    }

    pub fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self
            .1
            .checked_add(n)
            .ok_or_else(|| anyhow!("binary length overflow"))?;
        self.0
            .get(self.1..end)
            .ok_or_else(|| anyhow!("unexpected EOF"))
            .tap_ok(|_| self.1 += n)
    }

    pub fn read<T: BinaryData>(&mut self) -> Result<T> {
        T::read_binary(self)
    }

    pub fn uleb(&mut self) -> Result<u64> {
        let mut result = 0;
        let mut shift = 0;
        loop {
            let byte = self.read::<u8>()?;
            if shift >= 64
                || (shift == 63 && (byte & 0x7e != 0 || byte & 0x80 != 0))
            {
                return Err(anyhow!("ULEB128 value is too large"));
            }
            result |= ((byte & 0x7f) as u64) << shift;
            if byte & 0x80 == 0 {
                break Ok(result);
            }
            shift += 7;
        }
    }
}

pub struct BinaryWriter<'a>(&'a mut Vec<u8>);

impl<'a> BinaryWriter<'a> {
    pub fn new(vec: &'a mut Vec<u8>) -> Self {
        Self(vec)
    }

    pub fn array<T: BinaryData>(&mut self, v: &[T]) -> Result<()> {
        self.uleb(v.len() as _)?;
        for element in v {
            element.write_binary(self)?;
        }
        Ok(())
    }

    #[inline]
    pub fn write<T: BinaryData>(&mut self, v: &T) -> Result<()> {
        v.write_binary(self)
    }

    #[inline]
    pub fn write_val<T: BinaryData>(&mut self, v: T) -> Result<()> {
        v.write_binary(self)
    }

    pub fn uleb(&mut self, mut v: u64) -> Result<()> {
        loop {
            let mut byte = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                byte |= 0x80;
            }
            self.write_val(byte)?;
            if v == 0 {
                break Ok(());
            }
        }
    }
}

impl BinaryData for () {
    fn read_binary(_r: &mut BinaryReader<'_>) -> Result<Self> {
        Ok(())
    }

    fn write_binary(&self, _w: &mut BinaryWriter<'_>) -> Result<()> {
        Ok(())
    }
}

impl BinaryData for i8 {
    fn read_binary(r: &mut BinaryReader<'_>) -> Result<Self> {
        Ok(r.byte()? as i8)
    }

    fn write_binary(&self, w: &mut BinaryWriter<'_>) -> Result<()> {
        w.0.push(*self as u8);
        Ok(())
    }
}

impl BinaryData for u8 {
    fn read_binary(r: &mut BinaryReader<'_>) -> Result<Self> {
        r.byte()
    }

    fn write_binary(&self, w: &mut BinaryWriter<'_>) -> Result<()> {
        w.0.push(*self);
        Ok(())
    }
}

impl BinaryData for u16 {
    fn read_binary(r: &mut BinaryReader<'_>) -> Result<Self> {
        Ok(LE::read_u16(r.take(2)?))
    }

    fn write_binary(&self, w: &mut BinaryWriter<'_>) -> Result<()> {
        w.0.extend_from_slice(&self.to_le_bytes());
        Ok(())
    }
}

impl BinaryData for u32 {
    fn read_binary(r: &mut BinaryReader<'_>) -> Result<Self> {
        Ok(LE::read_u32(r.take(4)?))
    }

    fn write_binary(&self, w: &mut BinaryWriter<'_>) -> Result<()> {
        w.0.extend_from_slice(&self.to_le_bytes());
        Ok(())
    }
}

impl BinaryData for u64 {
    fn read_binary(r: &mut BinaryReader<'_>) -> Result<Self> {
        Ok(LE::read_u64(r.take(8)?))
    }

    fn write_binary(&self, w: &mut BinaryWriter<'_>) -> Result<()> {
        w.0.extend_from_slice(&self.to_le_bytes());
        Ok(())
    }
}

impl BinaryData for i32 {
    fn read_binary(r: &mut BinaryReader<'_>) -> Result<Self> {
        Ok(LE::read_i32(r.take(4)?))
    }

    fn write_binary(&self, w: &mut BinaryWriter<'_>) -> Result<()> {
        w.0.extend_from_slice(&self.to_le_bytes());
        Ok(())
    }
}

impl BinaryData for i64 {
    fn read_binary(r: &mut BinaryReader<'_>) -> Result<Self> {
        Ok(LE::read_i64(r.take(8)?))
    }

    fn write_binary(&self, w: &mut BinaryWriter<'_>) -> Result<()> {
        w.0.extend_from_slice(&self.to_le_bytes());
        Ok(())
    }
}

impl BinaryData for bool {
    fn read_binary(r: &mut BinaryReader<'_>) -> Result<Self> {
        Ok(r.byte()? == 1)
    }

    fn write_binary(&self, w: &mut BinaryWriter<'_>) -> Result<()> {
        w.write_val(*self as u8)
    }
}

impl BinaryData for f32 {
    fn read_binary(r: &mut BinaryReader<'_>) -> Result<Self> {
        let value = LE::read_f32(r.take(4)?);
        if !value.is_finite() {
            return Err(anyhow!("non-finite f32 in wire packet"));
        }
        Ok(value)
    }

    fn write_binary(&self, w: &mut BinaryWriter<'_>) -> Result<()> {
        if !self.is_finite() {
            return Err(anyhow!("non-finite f32 in wire packet"));
        }
        w.0.extend_from_slice(&self.to_le_bytes());
        Ok(())
    }
}

impl BinaryData for f64 {
    fn read_binary(r: &mut BinaryReader<'_>) -> Result<Self> {
        let value = LE::read_f64(r.take(8)?);
        if !value.is_finite() {
            return Err(anyhow!("non-finite f64 in wire packet"));
        }
        Ok(value)
    }

    fn write_binary(&self, w: &mut BinaryWriter<'_>) -> Result<()> {
        if !self.is_finite() {
            return Err(anyhow!("non-finite f64 in wire packet"));
        }
        w.0.extend_from_slice(&self.to_le_bytes());
        Ok(())
    }
}

impl BinaryData for String {
    fn read_binary(r: &mut BinaryReader<'_>) -> Result<Self> {
        let len = r.uleb()? as usize;
        let bytes = r.take(len)?;
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|err| anyhow!("invalid utf-8 string: {err}"))
    }

    fn write_binary(&self, w: &mut BinaryWriter<'_>) -> Result<()> {
        w.uleb(self.len() as _)?;
        w.0.extend_from_slice(self.as_bytes());
        Ok(())
    }
}

impl<A: BinaryData, B: BinaryData> BinaryData for (A, B) {
    fn read_binary(r: &mut BinaryReader<'_>) -> Result<Self> {
        Ok((r.read()?, r.read()?))
    }

    fn write_binary(&self, w: &mut BinaryWriter<'_>) -> Result<()> {
        w.write(&self.0)?;
        w.write(&self.1)?;
        Ok(())
    }
}

impl<T: BinaryData> BinaryData for Option<T> {
    fn read_binary(r: &mut BinaryReader<'_>) -> Result<Self> {
        Ok(if r.read::<bool>()? {
            Some(r.read()?)
        } else {
            None
        })
    }

    fn write_binary(&self, w: &mut BinaryWriter<'_>) -> Result<()> {
        match self {
            Some(val) => {
                w.write_val(true)?;
                w.write(val)?;
            }
            None => {
                w.write_val(false)?;
            }
        }
        Ok(())
    }
}

impl<A: BinaryData, B: BinaryData> BinaryData for Result<A, B> {
    fn read_binary(r: &mut BinaryReader<'_>) -> Result<Self> {
        Ok(if r.read::<bool>()? {
            Ok(r.read()?)
        } else {
            Err(r.read()?)
        })
    }

    fn write_binary(&self, w: &mut BinaryWriter<'_>) -> Result<()> {
        match self {
            Ok(val) => {
                w.write_val(true)?;
                w.write(val)?;
            }
            Err(err) => {
                w.write_val(false)?;
                w.write(err)?;
            }
        }
        Ok(())
    }
}

impl<T: BinaryData> BinaryData for Vec<T> {
    fn read_binary(r: &mut BinaryReader<'_>) -> Result<Self> {
        r.array()
    }

    fn write_binary(&self, w: &mut BinaryWriter<'_>) -> Result<()> {
        w.array(self)
    }
}

impl<K: BinaryData + Eq + Hash, V: BinaryData> BinaryData for HashMap<K, V> {
    fn read_binary(r: &mut BinaryReader<'_>) -> Result<Self> {
        (0..r.uleb()?).map(|_| r.read::<(K, V)>()).collect()
    }

    fn write_binary(&self, w: &mut BinaryWriter<'_>) -> Result<()> {
        w.uleb(self.len() as _)?;
        for (k, v) in self {
            k.write_binary(w)?;
            v.write_binary(w)?;
        }
        Ok(())
    }
}

impl BinaryData for Uuid {
    fn read_binary(r: &mut BinaryReader<'_>) -> Result<Self> {
        let low = r.read()?;
        let high = r.read()?;
        Ok(Self::from_u64_pair(high, low))
    }

    fn write_binary(&self, w: &mut BinaryWriter<'_>) -> Result<()> {
        let (high, low) = self.as_u64_pair();
        w.write_val(low)?;
        w.write_val(high)?;
        Ok(())
    }
}

impl BinaryData for DateTime<Utc> {
    fn read_binary(r: &mut BinaryReader<'_>) -> Result<Self> {
        Utc.timestamp_millis_opt(r.read::<i64>()?)
            .single()
            .ok_or_else(|| anyhow!("invalid timestamp"))
    }

    fn write_binary(&self, w: &mut BinaryWriter<'_>) -> Result<()> {
        w.write_val(self.timestamp_millis())
    }
}

impl BinaryData for Number {
    fn read_binary(r: &mut BinaryReader<'_>) -> Result<Self> {
        match u8::read_binary(r)? {
            0 => Ok(Number::from(u64::read_binary(r)?)),
            1 => Ok(Number::from(i64::read_binary(r)?)),
            2 => Number::from_f64(f64::read_binary(r)?)
                .ok_or_else(|| anyhow!("invalid f64 for json number (NaN or Inf)")),
            _ => Err(anyhow!("invalid number type tag")),
        }
    }

    fn write_binary(&self, w: &mut BinaryWriter<'_>) -> Result<()> {
        if let Some(v) = self.as_u64() {
            0u8.write_binary(w)?;
            v.write_binary(w)?;
        } else if let Some(v) = self.as_i64() {
            1u8.write_binary(w)?;
            v.write_binary(w)?;
        } else if let Some(v) = self.as_f64() {
            2u8.write_binary(w)?;
            v.write_binary(w)?;
        } else {
            return Err(anyhow!("unrepresentable json number"));
        }
        Ok(())
    }
}

const MAX_JSON_DEPTH: usize = 64;
const MAX_JSON_CONTAINER_LEN: usize = 4096;

fn read_value(r: &mut BinaryReader<'_>, depth: usize) -> Result<Value> {
    if depth > MAX_JSON_DEPTH {
        return Err(anyhow!("json value nesting too deep"));
    }
    match u8::read_binary(r)? {
        0 => Ok(Value::Null),
        1 => Ok(Value::Bool(bool::read_binary(r)?)),
        2 => Ok(Value::Number(Number::read_binary(r)?)),
        3 => Ok(Value::String(String::read_binary(r)?)),
        4 => {
            let size = r.uleb()? as usize;
            if size > MAX_JSON_CONTAINER_LEN {
                return Err(anyhow!("json array too large"));
            }
            let mut items = Vec::with_capacity(size.min(64));
            for _ in 0..size {
                items.push(read_value(r, depth + 1)?);
            }
            Ok(Value::Array(items))
        }
        5 => {
            let size = r.uleb()? as usize;
            if size > MAX_JSON_CONTAINER_LEN {
                return Err(anyhow!("json object too large"));
            }
            let mut map = serde_json::Map::new();
            for _ in 0..size {
                let key = String::read_binary(r)?;
                map.insert(key, read_value(r, depth + 1)?);
            }
            Ok(Value::Object(map))
        }
        _ => Err(anyhow!("invalid json value type")),
    }
}

fn write_value(value: &Value, w: &mut BinaryWriter<'_>, depth: usize) -> Result<()> {
    if depth > MAX_JSON_DEPTH {
        return Err(anyhow!("json value nesting too deep"));
    }
    match value {
        Value::Null => 0u8.write_binary(w)?,
        Value::Bool(f) => {
            1u8.write_binary(w)?;
            f.write_binary(w)?;
        }
        Value::Number(n) => {
            2u8.write_binary(w)?;
            n.write_binary(w)?;
        }
        Value::String(n) => {
            3u8.write_binary(w)?;
            n.write_binary(w)?;
        }
        Value::Array(vec) => {
            if vec.len() > MAX_JSON_CONTAINER_LEN {
                return Err(anyhow!("json array too large"));
            }
            4u8.write_binary(w)?;
            w.uleb(vec.len() as u64)?;
            for item in vec {
                write_value(item, w, depth + 1)?;
            }
        }
        Value::Object(map) => {
            if map.len() > MAX_JSON_CONTAINER_LEN {
                return Err(anyhow!("json object too large"));
            }
            5u8.write_binary(w)?;
            w.uleb(map.len() as u64)?;
            for (k, v) in map {
                k.write_binary(w)?;
                write_value(v, w, depth + 1)?;
            }
        }
    }
    Ok(())
}

impl BinaryData for Value {
    fn read_binary(r: &mut BinaryReader<'_>) -> Result<Self> {
        read_value(r, 0)
    }

    fn write_binary(&self, w: &mut BinaryWriter<'_>) -> Result<()> {
        write_value(self, w, 0)
    }
}
