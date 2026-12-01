//! MSI database table schema and columnar row serialization (adapted from `rust-msi`).

use crate::stringpool::{StringPool, StringRef};

// Column type bitfield flags in `_Columns.Type`:
const COL_VALID_BIT: i32 = 0x0100;
const COL_LOCALIZABLE_BIT: i32 = 0x0200;
const COL_SHORT_BIT: i32 = 0x0400;
const COL_STRING_BIT: i32 = 0x0800;
const COL_NULLABLE_BIT: i32 = 0x1000;
const COL_PRIMARY_KEY_BIT: i32 = 0x2000;

#[derive(Clone, Copy, Debug)]
pub(crate) enum ColumnType {
    Int16,
    Int32,
    Str(usize),
}

impl ColumnType {
    fn base_bits(self) -> i32 {
        match self {
            Self::Int16 => COL_SHORT_BIT | 0x0002,
            Self::Int32 => 0x0004,
            Self::Str(max_len) => COL_STRING_BIT | COL_SHORT_BIT | (max_len as i32),
        }
    }

    fn write_value(self, out: &mut Vec<u8>, value: ValueRef, long_refs: bool) {
        match self {
            Self::Int16 => match value {
                ValueRef::Null => out.extend_from_slice(&0i16.to_le_bytes()),
                ValueRef::Int(n) => {
                    let encoded = (n as i16) ^ -0x8000;
                    out.extend_from_slice(&encoded.to_le_bytes());
                }
                ValueRef::Str(_) => panic!("string written to Int16 column"),
            },
            Self::Int32 => match value {
                ValueRef::Null => out.extend_from_slice(&0i32.to_le_bytes()),
                ValueRef::Int(n) => {
                    let encoded = n ^ -0x8000_0000;
                    out.extend_from_slice(&encoded.to_le_bytes());
                }
                ValueRef::Str(_) => panic!("string written to Int32 column"),
            },
            Self::Str(_) => match value {
                ValueRef::Null => StringRef::write(out, None, long_refs),
                ValueRef::Str(sref) => StringRef::write(out, Some(sref), long_refs),
                ValueRef::Int(_) => panic!("int written to Str column"),
            },
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Column {
    pub(crate) name: &'static str,
    pub(crate) coltype: ColumnType,
    pub(crate) primary_key: bool,
    pub(crate) nullable: bool,
    pub(crate) localizable: bool,
}

impl Column {
    pub(crate) const fn pk_str(name: &'static str, max_len: usize) -> Self {
        Self {
            name,
            coltype: ColumnType::Str(max_len),
            primary_key: true,
            nullable: false,
            localizable: false,
        }
    }

    pub(crate) const fn pk_i16(name: &'static str) -> Self {
        Self {
            name,
            coltype: ColumnType::Int16,
            primary_key: true,
            nullable: false,
            localizable: false,
        }
    }

    pub(crate) const fn str(name: &'static str, max_len: usize) -> Self {
        Self {
            name,
            coltype: ColumnType::Str(max_len),
            primary_key: false,
            nullable: false,
            localizable: false,
        }
    }

    pub(crate) const fn opt_str(name: &'static str, max_len: usize) -> Self {
        Self {
            name,
            coltype: ColumnType::Str(max_len),
            primary_key: false,
            nullable: true,
            localizable: false,
        }
    }

    pub(crate) const fn i16(name: &'static str) -> Self {
        Self {
            name,
            coltype: ColumnType::Int16,
            primary_key: false,
            nullable: false,
            localizable: false,
        }
    }

    pub(crate) const fn opt_i16(name: &'static str) -> Self {
        Self {
            name,
            coltype: ColumnType::Int16,
            primary_key: false,
            nullable: true,
            localizable: false,
        }
    }

    pub(crate) const fn i32(name: &'static str) -> Self {
        Self {
            name,
            coltype: ColumnType::Int32,
            primary_key: false,
            nullable: false,
            localizable: false,
        }
    }

    pub(crate) const fn localizable(mut self) -> Self {
        self.localizable = true;
        self
    }

    pub(crate) fn type_bits(&self) -> i32 {
        let mut bits = self.coltype.base_bits() | COL_VALID_BIT;
        if self.primary_key {
            bits |= COL_PRIMARY_KEY_BIT;
        }
        if self.nullable {
            bits |= COL_NULLABLE_BIT;
        }
        if self.localizable {
            bits |= COL_LOCALIZABLE_BIT;
        }
        bits
    }
}

#[derive(Clone, Debug)]
pub(crate) enum Value {
    Null,
    Int(i32),
    Str(String),
}

impl From<i32> for Value {
    fn from(v: i32) -> Self {
        Self::Int(v)
    }
}

impl From<&str> for Value {
    fn from(v: &str) -> Self {
        Self::Str(v.to_owned())
    }
}

impl From<String> for Value {
    fn from(v: String) -> Self {
        Self::Str(v)
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum ValueRef {
    Null,
    Int(i32),
    Str(StringRef),
}

pub(crate) struct Table {
    pub(crate) name: &'static str,
    pub(crate) columns: Vec<Column>,
    pub(crate) rows: Vec<Vec<Value>>,
}

impl Table {
    pub(crate) fn new(name: &'static str, columns: Vec<Column>) -> Self {
        Self {
            name,
            columns,
            rows: Vec::new(),
        }
    }

    pub(crate) fn add_row(&mut self, row: Vec<Value>) {
        debug_assert_eq!(row.len(), self.columns.len());
        self.rows.push(row);
    }

    /// Intern all string values in this table and return resolved rows.
    pub(crate) fn intern_rows(&self, pool: &mut StringPool) -> Vec<Vec<ValueRef>> {
        self.rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|val| match val {
                        Value::Null => ValueRef::Null,
                        Value::Int(n) => ValueRef::Int(*n),
                        Value::Str(s) => ValueRef::Str(pool.intern(s.clone())),
                    })
                    .collect()
            })
            .collect()
    }

    /// Serialize resolved rows in MSI columnar order (sorted by primary key / row order).
    pub(crate) fn encode_rows(&self, mut rows: Vec<Vec<ValueRef>>, long_refs: bool) -> Vec<u8> {
        rows.sort();
        let mut out = Vec::new();
        for (col_idx, col) in self.columns.iter().enumerate() {
            for row in &rows {
                col.coltype.write_value(&mut out, row[col_idx], long_refs);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::Column;

    #[test]
    fn column_type_bits_match_windows_installer_schema() {
        assert_eq!(Column::pk_str("Property", 72).type_bits(), 0x2d48);
        assert_eq!(Column::str("Value", 0).localizable().type_bits(), 0x0f00);
        assert_eq!(
            Column::str("FileName", 255).localizable().type_bits(),
            0x0fff
        );
        assert_eq!(Column::opt_str("Version", 72).type_bits(), 0x1d48);
        assert_eq!(Column::i16("Sequence").type_bits(), 0x0502);
        assert_eq!(Column::opt_i16("Attributes").type_bits(), 0x1502);
        assert_eq!(Column::pk_i16("DiskId").type_bits(), 0x2502);
        assert_eq!(Column::i32("FileSize").type_bits(), 0x0104);
    }
}
