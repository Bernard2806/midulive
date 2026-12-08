//! Tablas MP4 en su representación final, con un bloque en RAM por tabla.
//! Los bloques completos se vuelcan a un archivo anónimo que se libera al cerrar.
use crate::i18n::tr;
use std::fs::File;
use std::io::{self, Seek, Write};

const BLOCK: usize = 64 * 1024;

#[derive(Default)]
pub(super) struct Table {
    file: Option<File>,
    tail: Vec<u8>,
    len: u64,
}

impl Table {
    pub fn append(&mut self, entry: &[u8]) -> io::Result<()> {
        if self.tail.len() + entry.len() > BLOCK {
            if self.file.is_none() {
                self.file = Some(tempfile::tempfile()?);
            }
            self.file.as_mut().unwrap().write_all(&self.tail)?;
            self.tail.clear();
        }
        self.tail.extend_from_slice(entry);
        self.len += entry.len() as u64;
        Ok(())
    }

    fn write_to(&self, out: &mut impl Write) -> io::Result<()> {
        if let Some(mut file) = self.file.as_ref() {
            file.rewind()?;
            io::copy(&mut file, out)?;
        }
        out.write_all(&self.tail)
    }
}

/// Agrupa valores iguales (stts y ctts), incluido el último tramo aún abierto.
#[derive(Default)]
pub(super) struct Runs {
    completed: Table,
    count: u32,
    value: u32,
}

impl Runs {
    pub fn push(&mut self, value: u32) -> io::Result<()> {
        if self.count != 0 && self.value != value {
            self.completed.append(&self.count.to_be_bytes())?;
            self.completed.append(&self.value.to_be_bytes())?;
            self.count = 0;
        }
        self.value = value;
        self.count += 1;
        Ok(())
    }

    pub fn write<'a>(&'a self, b: &mut Boxes<'a>) {
        self.write_with(b, None);
    }

    /// Como `write`, como si antes se hubiera añadido `extra` (sin añadirlo):
    /// un índice intermedio necesita la duración de la última muestra.
    pub fn write_with<'a>(&'a self, b: &mut Boxes<'a>, extra: Option<u32>) {
        let open = (self.count > 0).then_some((self.count, self.value));
        let (open, tail) = match extra {
            None => (open, None),
            Some(value) if open.is_some_and(|(_, v)| v == value) => (open.map(|(count, v)| (count + 1, v)), None),
            Some(value) => (open, Some((1, value))),
        };
        let entries = (self.completed.len / 8) as u32 + u32::from(open.is_some()) + u32::from(tail.is_some());
        b.bytes.extend_from_slice(&entries.to_be_bytes());
        b.table(&self.completed);
        for (count, value) in open.into_iter().chain(tail) {
            b.bytes.extend_from_slice(&count.to_be_bytes());
            b.bytes.extend_from_slice(&value.to_be_bytes());
        }
    }
}

/// Sólo las cabeceras y los campos pequeños viven aquí. Las tablas se intercalan
/// al escribir; los tamaños de las cajas incluyen esos bytes desde el principio.
#[derive(Default)]
pub(super) struct Boxes<'a> {
    pub bytes: Vec<u8>,
    tables: Vec<(usize, &'a Table)>,
    table_bytes: u64,
}

impl<'a> Boxes<'a> {
    pub fn len(&self) -> u64 {
        self.bytes.len() as u64 + self.table_bytes
    }

    pub fn table(&mut self, table: &'a Table) {
        self.tables.push((self.bytes.len(), table));
        self.table_bytes += table.len;
    }

    pub fn write_to(&self, out: &mut impl Write) -> io::Result<()> {
        // El escritor usa cabeceras de caja de 32 bits, incluso para moov.
        if self.len() > u64::from(u32::MAX) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                tr("Índice MP4 demasiado grande", "MP4 index too large"),
            ));
        }
        let mut start = 0;
        for &(end, table) in &self.tables {
            out.write_all(&self.bytes[start..end])?;
            table.write_to(out)?;
            start = end;
        }
        out.write_all(&self.bytes[start..])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_spilled_blocks_and_partial_tail_in_order() {
        let mut table = Table::default();
        let mut expected = Vec::new();
        for n in 0..40_001u32 {
            table.append(&n.to_be_bytes()).unwrap();
            expected.extend_from_slice(&n.to_be_bytes());
        }
        assert!(table.file.is_some() && table.tail.capacity() <= BLOCK);
        let mut boxes = Boxes::default();
        boxes.bytes.push(1);
        boxes.table(&table);
        boxes.bytes.push(2);
        let mut result = Vec::new();
        boxes.write_to(&mut result).unwrap();
        assert_eq!(result[0], 1);
        assert_eq!(&result[1..result.len() - 1], expected);
        assert_eq!(result.last(), Some(&2));
    }
}
