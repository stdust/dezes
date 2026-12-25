pub mod assemble;
#[cfg(test)]
mod bitness;
pub mod draw;
pub mod encoding;
pub mod events;
pub mod imports;
pub mod nav;
pub mod sections;
pub mod string_ref;
pub mod string_ref_dialog;
pub mod theme;
pub mod xref;
pub mod xref_dialog;

pub use encoding::DisasmCommentEncoding;

pub fn make_formatter(always_mem_size: bool) -> iced_x86::IntelFormatter {
    use iced_x86::Formatter;
    let mut formatter = iced_x86::IntelFormatter::new();
    formatter.options_mut().set_first_operand_char_index(0);
    formatter.options_mut().set_hex_prefix("0x");
    formatter.options_mut().set_hex_suffix("");
    formatter.options_mut().set_leading_zeroes(false);
    if always_mem_size {
        formatter
            .options_mut()
            .set_memory_size_options(iced_x86::MemorySizeOptions::Always);
    }
    formatter
}

