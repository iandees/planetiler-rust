//! The charset of `.dbf` text, named by a shapefile's `.cpg` file or
//! [`ShapefileOptions::charset`](crate::reader::shapefile_options::ShapefileOptions::charset). Upstream uses Java's
//! `Charset`; this covers the Unicode, ISO-8859, Windows, DOS and East Asian charsets that `.cpg` files name.

use std::path::Path;

use encoding_rs::Encoding;
use oem_cp::code_table::DECODING_TABLE_CP_MAP;
use oem_cp::code_table_type::TableType;
use tracing::warn;

#[derive(Clone, Copy, Debug)]
pub(crate) enum Charset {
    /// ISO-8859-1: each byte is the code point. (`encoding_rs` treats it as windows-1252.)
    Latin1,
    Encoding(&'static Encoding),
    /// A DOS code page that `encoding_rs` doesn't have.
    Dos(&'static TableType),
}

impl Charset {
    pub(crate) const LATIN1: Charset = Charset::Latin1;

    /// The charset named on the first line of a `.cpg` file, or `None` if there is none or it is unknown.
    pub(crate) fn from_cpg(cpg: &str, input: &Path) -> Option<Charset> {
        let name = cpg.trim().lines().next()?.trim();
        if name.is_empty() {
            return None;
        }
        let charset = Charset::for_name(name);
        if charset.is_none() {
            warn!("Ignoring unknown charset \"{name}\" in .cpg file of {}", input.display());
        }
        charset
    }

    /// The charset with this name or Windows / DOS code page number.
    pub(crate) fn for_name(name: &str) -> Option<Charset> {
        let normalized = name.trim().to_ascii_lowercase().replace(['-', '_'], "");
        let number =
            ["windows", "cp", "ibm"].iter().find_map(|prefix| normalized.strip_prefix(prefix)).unwrap_or(&normalized);
        if let Ok(code_page) = number.parse::<u16>() {
            return Charset::for_code_page(code_page);
        }
        match normalized.as_str() {
            "iso88591" | "latin1" | "usascii" | "ascii" => Some(Charset::Latin1),
            // the labels of the WHATWG Encoding Standard, with and without hyphens
            _ => Encoding::for_label(name.trim().as_bytes())
                .or_else(|| Encoding::for_label(normalized.as_bytes()))
                .map(Charset::Encoding),
        }
    }

    fn for_code_page(code_page: u16) -> Option<Charset> {
        let encoding = match code_page {
            65001 => encoding_rs::UTF_8,
            866 => encoding_rs::IBM866,
            874 => encoding_rs::WINDOWS_874,
            932 => encoding_rs::SHIFT_JIS,
            936 => encoding_rs::GBK,
            949 => encoding_rs::EUC_KR,
            950 => encoding_rs::BIG5,
            1250..=1258 => Encoding::for_label(format!("windows-{code_page}").as_bytes())?,
            _ => return DECODING_TABLE_CP_MAP.get(&code_page).map(Charset::Dos),
        };
        Some(Charset::Encoding(encoding))
    }

    pub(crate) fn decode(self, bytes: &[u8]) -> String {
        match self {
            Charset::Latin1 => bytes.iter().map(|&b| b as char).collect(),
            Charset::Encoding(encoding) => encoding.decode_without_bom_handling(bytes).0.into_owned(),
            Charset::Dos(table) => table.decode_string_lossy(bytes),
        }
    }
}
