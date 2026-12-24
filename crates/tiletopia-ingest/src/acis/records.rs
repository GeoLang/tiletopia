use super::AcisError;
use std::cell::Cell;

const SAB_SIGNATURES: [(&[u8], usize); 3] = [
    (b"ACIS BinaryFile", 4),
    (b"ASM BinaryFile4", 4),
    (b"ASM BinaryFile8", 8),
];

const MAX_NAME_PARTS: usize = 16;
const MOST_READS_PER_TOKEN: usize = 200;

// save formats of acis itself end below this, and autodesk's shapemanager counts from 20000
const FIRST_SHAPEMANAGER_FORMAT: i64 = 20_000;
// records before 103 write references without a $
const FIRST_FORMAT_READ: i64 = 103;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Token<'a> {
    Number(f64),
    Reference(i64),
    Word(&'a str),
    Logical(bool),
    Open,
    Close,
}

pub(super) struct Record<'a> {
    pub name: &'a str,
    // sat joins a record's class and its base classes by hyphens, such as plane-surface
    pub base: &'a str,
    fields: &'a [u8],
}

#[derive(Clone, Copy)]
enum Encoding {
    Text,
    Binary { word_bytes: usize },
}

pub(super) struct Records<'a> {
    pub format: i64,
    encoding: Encoding,
    records: Vec<Record<'a>>,
    tokens_left_to_read: Cell<usize>,
}

pub(super) fn is_binary(data: &[u8]) -> bool {
    SAB_SIGNATURES
        .iter()
        .any(|(signature, _)| data.starts_with(signature))
}

pub(crate) fn decipher(data: &[u8]) -> Vec<u8> {
    // autocad stores each sat character as 159 minus its code, and spaces and line ends as they are
    data.iter()
        .map(|&byte| {
            if (33..=126).contains(&byte) {
                159 - byte
            } else {
                byte
            }
        })
        .collect()
}

fn first_and_last_part<'a>(first: &'a str, last: &'a str) -> (&'a str, &'a str) {
    (
        first.split('-').next().unwrap_or(first),
        last.rsplit('-').next().unwrap_or(last),
    )
}

struct Scanner<'a> {
    bytes: &'a [u8],
    position: usize,
    encoding: Encoding,
}

fn text(bytes: &[u8]) -> &str {
    // strings are attribute names in the code page of the writing machine, and no geometry field has one
    std::str::from_utf8(bytes).unwrap_or_default()
}

impl<'a> Scanner<'a> {
    fn take(&mut self, count: usize) -> Result<&'a [u8], AcisError> {
        let bytes = self
            .position
            .checked_add(count)
            .and_then(|end| self.bytes.get(self.position..end))
            .ok_or_else(|| AcisError::Malformed("the data ends inside a field".to_string()))?;
        self.position += count;
        Ok(bytes)
    }

    fn array<const COUNT: usize>(&mut self) -> Result<[u8; COUNT], AcisError> {
        Ok(self
            .take(COUNT)?
            .try_into()
            .expect("take returns COUNT bytes"))
    }

    fn real(&mut self) -> Result<f64, AcisError> {
        Ok(f64::from_le_bytes(self.array()?))
    }

    fn word(&mut self, word_bytes: usize) -> Result<i64, AcisError> {
        Ok(if word_bytes == 8 {
            i64::from_le_bytes(self.array()?)
        } else {
            i64::from(i32::from_le_bytes(self.array()?))
        })
    }

    fn counted(&mut self, count: i64) -> Result<&'a str, AcisError> {
        let count = usize::try_from(count)
            .map_err(|_| AcisError::Malformed(format!("a string of {count} bytes")))?;
        Ok(text(self.take(count)?))
    }

    fn skip_whitespace(&mut self) {
        while self
            .bytes
            .get(self.position)
            .is_some_and(|byte| byte.is_ascii_whitespace() || *byte == 0)
        {
            self.position += 1;
        }
    }

    fn text_field(&mut self) -> Option<&'a [u8]> {
        self.skip_whitespace();
        let start = self.position;
        let first = *self.bytes.get(start)?;
        self.position += 1;
        // autocad can write a record's name directly after the # that ends the one before
        if !b"{}#".contains(&first) {
            while self
                .bytes
                .get(self.position)
                .is_some_and(|byte| !byte.is_ascii_whitespace() && !b"{}\0".contains(byte))
            {
                self.position += 1;
            }
        }
        Some(&self.bytes[start..self.position])
    }

    fn text_string(&mut self, count: &[u8]) -> Result<&'a str, AcisError> {
        let count = text(count)
            .parse()
            .map_err(|_| AcisError::Malformed("a string has no length".to_string()))?;
        if count == 0 {
            return Ok("");
        }
        self.take(1)?;
        self.counted(count)
    }

    fn text_token(&mut self) -> Result<Option<Token<'a>>, AcisError> {
        let field = self
            .text_field()
            .ok_or_else(|| AcisError::Malformed("the data ends inside a record".to_string()))?;
        Ok(Some(match field {
            b"#" => return Ok(None),
            b"{" => Token::Open,
            b"}" => Token::Close,
            [b'$', digits @ ..] => Token::Reference(
                text(digits)
                    .parse()
                    .map_err(|_| AcisError::Malformed("a reference has no number".to_string()))?,
            ),
            [b'@', count @ ..] if !count.is_empty() => Token::Word(self.text_string(count)?),
            [b'0'..=b'9' | b'-' | b'+' | b'.', ..] => match text(field).parse() {
                Ok(number) => Token::Number(number),
                Err(_) => Token::Word(text(field)),
            },
            _ => Token::Word(text(field)),
        }))
    }

    fn binary_tokens(
        &mut self,
        word_bytes: usize,
        tokens: &mut impl FnMut(Token<'a>),
    ) -> Result<bool, AcisError> {
        let [tag] = self.array()?;
        let token = match tag {
            2 => Token::Number(f64::from(self.array::<1>()?[0])),
            3 => Token::Number(f64::from(i16::from_le_bytes(self.array()?))),
            4 | 21 => Token::Number(self.word(word_bytes)? as f64),
            5 => Token::Number(f64::from(f32::from_le_bytes(self.array()?))),
            6 => Token::Number(self.real()?),
            7 | 13 | 14 => {
                let [count] = self.array()?;
                Token::Word(self.counted(i64::from(count))?)
            }
            8 => {
                let count = u16::from_le_bytes(self.array()?);
                Token::Word(self.counted(i64::from(count))?)
            }
            9 | 18 => {
                let count = self.word(word_bytes)?;
                Token::Word(self.counted(count)?)
            }
            10 => Token::Logical(true),
            11 => Token::Logical(false),
            12 => Token::Reference(self.word(word_bytes)?),
            15 => Token::Open,
            16 => Token::Close,
            17 => return Ok(false),
            19 | 20 => {
                tokens(Token::Number(self.real()?));
                tokens(Token::Number(self.real()?));
                Token::Number(self.real()?)
            }
            22 => {
                tokens(Token::Number(self.real()?));
                Token::Number(self.real()?)
            }
            23 => Token::Number(i64::from_le_bytes(self.array()?) as f64),
            _ => return Err(AcisError::Malformed(format!("SAB has no field type {tag}"))),
        };
        tokens(token);
        Ok(true)
    }

    fn for_each_token(&mut self, mut each: impl FnMut(Token<'a>)) -> Result<(), AcisError> {
        match self.encoding {
            Encoding::Text => {
                while let Some(token) = self.text_token()? {
                    each(token);
                }
            }
            Encoding::Binary { word_bytes } => while self.binary_tokens(word_bytes, &mut each)? {},
        }
        Ok(())
    }

    fn record_name(&mut self) -> Result<Option<(&'a str, &'a str)>, AcisError> {
        match self.encoding {
            Encoding::Text => {
                let Some(mut field) = self.text_field() else {
                    return Ok(None);
                };
                // a sat file may write each record's number before its name, as -12
                if let [b'-', b'0'..=b'9', ..] = field {
                    field = self.text_field().unwrap_or_default();
                }
                Ok(Some(first_and_last_part(text(field), text(field))))
            }
            Encoding::Binary { .. } => {
                if self.position == self.bytes.len() {
                    return Ok(None);
                }
                let mut name = None;
                for _ in 0..MAX_NAME_PARTS {
                    let [tag, count] = self.array()?;
                    let part = self.counted(i64::from(count))?;
                    let name = *name.get_or_insert(part);
                    match tag {
                        13 => return Ok(Some(first_and_last_part(name, part))),
                        14 => {}
                        _ => break,
                    }
                }
                Err(AcisError::Malformed("a record has no name".to_string()))
            }
        }
    }
}

// End-of-ACIS-data, and Begin-of-ACIS-History-Data before the earlier states of the model
const NAMES_AFTER_THE_MODEL: [&str; 3] = ["End", "Begin", "delta_state"];

impl<'a> Records<'a> {
    pub fn read(data: &'a [u8], most_items: usize) -> Result<Self, AcisError> {
        let signature = SAB_SIGNATURES
            .iter()
            .find(|(signature, _)| data.starts_with(signature));
        let mut scanner = Scanner {
            bytes: data,
            position: 0,
            encoding: Encoding::Text,
        };
        let format = match signature {
            Some(&(signature, word_bytes)) => {
                scanner.encoding = Encoding::Binary { word_bytes };
                scanner.position = signature.len();
                let format = scanner.word(word_bytes)?;
                for _ in 0..3 {
                    scanner.word(word_bytes)?;
                }
                // product, modeler and date, then the unit and two tolerances
                for _ in 0..6 {
                    scanner.binary_tokens(word_bytes, &mut |_| {})?;
                }
                format
            }
            None => scanner.text_header()?,
        };
        if format < FIRST_FORMAT_READ {
            return Err(AcisError::Unsupported(format!(
                "ACIS save format {format} is not read"
            )));
        }
        let mut records = Vec::new();
        let mut all_tokens = 0_usize;
        while let Some((name, base)) = scanner.record_name()? {
            if NAMES_AFTER_THE_MODEL.contains(&name) {
                break;
            }
            let start = scanner.position;
            let mut tokens = 0;
            scanner.for_each_token(|_| tokens += 1)?;
            // sat takes 2 bytes for a token that takes 24 in memory
            if records.len() >= most_items || tokens > most_items {
                return Err(AcisError::TooLarge(most_items));
            }
            all_tokens += tokens;
            records.push(Record {
                name,
                base,
                fields: &data[start..scanner.position],
            });
        }
        Ok(Self {
            format,
            encoding: scanner.encoding,
            records,
            tokens_left_to_read: Cell::new(all_tokens.saturating_mul(MOST_READS_PER_TOKEN)),
        })
    }

    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn indexes_of(&self, base: &str) -> impl Iterator<Item = usize> {
        (0..self.records.len()).filter(move |&index| self.records[index].base == base)
    }

    pub fn is_shapemanager(&self) -> bool {
        self.format >= FIRST_SHAPEMANAGER_FORMAT
    }

    fn get(&self, index: usize) -> Result<&Record<'a>, AcisError> {
        self.records.get(index).ok_or_else(|| {
            AcisError::Malformed(format!(
                "a reference names record {index} of {}",
                self.records.len()
            ))
        })
    }

    pub fn tokens(&self, index: usize) -> Result<Vec<Token<'a>>, AcisError> {
        let left = self.tokens_left_to_read.get();
        if left == 0 {
            return Err(AcisError::Unsupported(
                "its records refer to the same few records too often".to_string(),
            ));
        }
        let mut scanner = Scanner {
            bytes: self.get(index)?.fields,
            position: 0,
            encoding: self.encoding,
        };
        let mut tokens = Vec::new();
        scanner.for_each_token(|token| tokens.push(token))?;
        self.tokens_left_to_read
            .set(left.saturating_sub(tokens.len().max(1)));
        Ok(tokens)
    }

    pub fn name(&self, index: usize) -> Result<&'a str, AcisError> {
        Ok(self.get(index)?.name)
    }

    pub fn fields(&self, index: usize, base: &str) -> Result<Fields<'a>, AcisError> {
        let record = self.get(index)?;
        if record.base != base {
            return Err(AcisError::Malformed(format!(
                "record {index} is a {}, not a {base}",
                record.base
            )));
        }
        // topology and geometry records start with an attribute, and from 700 on an id and a pattern
        let mut fields = Fields {
            tokens: self.tokens(index)?,
            position: 0,
            record: index,
            name: record.name,
        };
        fields.reference()?;
        if self.format >= 700 {
            fields.number()?;
            if base != "transform" {
                if self.format >= 1100 && !self.is_shapemanager() {
                    fields.number()?;
                }
                fields.reference()?;
            }
        }
        Ok(fields)
    }
}

impl<'a> Scanner<'a> {
    fn text_header(&mut self) -> Result<i64, AcisError> {
        let not_sat = || AcisError::Malformed("the data is neither SAT nor SAB".to_string());
        let mut first_line = [0_i64; 4];
        for number in &mut first_line {
            *number = self
                .text_field()
                .and_then(|field| text(field).parse().ok())
                .ok_or_else(not_sat)?;
        }
        let format = first_line[0];
        // save formats below 200 have no line of product names and none of tolerances
        if format < 200 {
            return Ok(format);
        }
        for _ in 0..3 {
            let field = self.text_field().ok_or_else(not_sat)?;
            self.text_string(field.strip_prefix(b"@").unwrap_or(field))?;
        }
        for _ in 0..3 {
            self.text_field().ok_or_else(not_sat)?;
        }
        // later acis formats add a line with T and a string, or F
        let before_extension = self.position;
        match self.text_field() {
            Some(b"T") => {
                self.text_token()?;
            }
            Some(b"F") => {}
            _ => self.position = before_extension,
        }
        Ok(format)
    }
}

pub(super) struct Fields<'a> {
    pub tokens: Vec<Token<'a>>,
    pub position: usize,
    pub record: usize,
    pub name: &'a str,
}

impl<'a> Fields<'a> {
    fn unexpected(&self, wanted: &str) -> AcisError {
        AcisError::Malformed(format!(
            "record {} ({}) has no {wanted} at field {}",
            self.record, self.name, self.position
        ))
    }

    pub fn peek(&self) -> Option<Token<'a>> {
        self.tokens.get(self.position).copied()
    }

    pub fn reference(&mut self) -> Result<Option<usize>, AcisError> {
        let Some(Token::Reference(index)) = self.peek() else {
            return Err(self.unexpected("reference"));
        };
        self.position += 1;
        Ok(usize::try_from(index).ok())
    }

    pub fn number(&mut self) -> Result<f64, AcisError> {
        let Some(Token::Number(number)) = self.peek() else {
            return Err(self.unexpected("number"));
        };
        if !number.is_finite() {
            return Err(self.unexpected("finite number"));
        }
        self.position += 1;
        Ok(number)
    }

    pub fn count(&mut self) -> Result<usize, AcisError> {
        let number = self.number()?;
        // counted items have a field each, so a larger count is damage
        if number < 0.0 || number.fract() != 0.0 || number > self.tokens.len() as f64 {
            return Err(self.unexpected("count"));
        }
        Ok(number as usize)
    }

    pub fn vector(&mut self) -> Result<[f64; 3], AcisError> {
        Ok([self.number()?, self.number()?, self.number()?])
    }

    pub fn sense(&mut self, reversed: &str, forward: &str) -> Result<bool, AcisError> {
        // sab writes a logical here, and sat before 400 a number
        let is_reversed = match self.peek() {
            Some(Token::Logical(value)) => value,
            Some(Token::Number(number)) => number != 0.0,
            Some(Token::Word(word)) if word == reversed => true,
            Some(Token::Word(word)) if word == forward => false,
            _ => return Err(self.unexpected(reversed)),
        };
        self.position += 1;
        Ok(is_reversed)
    }

    pub fn bound(&mut self) -> Result<Option<f64>, AcisError> {
        // sat writes I for an open bound and F before a finite one
        if self.sense("F", "I")? {
            Ok(Some(self.number()?))
        } else {
            Ok(None)
        }
    }

    pub fn open(&mut self) -> Result<(), AcisError> {
        if self.peek() != Some(Token::Open) {
            return Err(self.unexpected("subtype"));
        }
        self.position += 1;
        Ok(())
    }

    pub fn leave_scope(&mut self) -> Result<(), AcisError> {
        let mut depth = 1_usize;
        while depth > 0 {
            match self.peek() {
                Some(Token::Open) => depth += 1,
                Some(Token::Close) => depth -= 1,
                Some(_) => {}
                None => return Err(self.unexpected("end of a subtype")),
            }
            self.position += 1;
        }
        Ok(())
    }

    pub fn word(&mut self) -> Result<&'a str, AcisError> {
        let Some(Token::Word(word)) = self.peek() else {
            return Err(self.unexpected("word"));
        };
        self.position += 1;
        Ok(word)
    }

    pub fn skip_numbers(&mut self) {
        while let Some(Token::Number(_)) = self.peek() {
            self.position += 1;
        }
    }
}
