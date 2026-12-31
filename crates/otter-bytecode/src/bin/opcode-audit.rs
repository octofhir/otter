//! Write the canonical opcode schema as JSON in discriminant order.

use otter_bytecode::opcode_schema::OPCODE_SCHEMA;
use std::io::{self, Write};

fn main() -> io::Result<()> {
    let mut out = io::BufWriter::new(io::stdout().lock());
    serde_json::to_writer_pretty(&mut out, OPCODE_SCHEMA)?;
    writeln!(out)?;
    out.flush()
}
