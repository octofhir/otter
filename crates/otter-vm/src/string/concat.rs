//! Scoped arithmetic's primitive concat formatting and cache owner.
//!
//! # Contents
//! - Traced small-integer and number string caches and canonical primitive
//!   conversion.
//! - One-result short Latin-1/int32 concatenation without a temporary string.
//! - Allocation-site placement of the strings one concatenation creates.
//!
//! # Invariants
//! The VM alone owns conversion and caching. The short path copies source bytes
//! into fixed stack storage before allocation; its integer input cannot move.
//! The general caller keeps every string operand in its handle arena.
//! Every string a concatenation creates for its result, including a number's
//! decimal text, takes the site's placement; cached number strings are shared
//! and keep the placement of the conversion that made them.
//!
//! # See also
//! - `crate::runtime_stubs::string` owns compiled collecting root publication.

use otter_gc::SitePlacement;

use crate::{Interpreter, JsString, Value, VmError, conversion, number};

impl Interpreter {
    /// Upper bound (exclusive) of the cached small-integer decimal strings.
    pub(crate) const SMALL_INT_STRING_CACHE: i32 =
        crate::string::number_strings::NUMBER_STRINGS_SMALL as i32;

    /// GC-traced cached decimal strings: the small integers' and the other
    /// recently converted numbers'.
    pub(crate) fn small_int_strings_for_trace(&self) -> impl Iterator<Item = &Value> {
        self.number_strings.strings()
    }

    /// Address of the number-string tables generated code reads.
    #[must_use]
    pub fn jit_number_strings_addr(&self) -> *const crate::string::number_strings::NumberStrings {
        std::ptr::from_ref(&*self.number_strings)
    }

    /// Address of the isolate's integer-key atom cache generated keyed
    /// accesses read.
    #[must_use]
    pub fn jit_index_atoms_addr(&self) -> *const u8 {
        crate::isolate_names::IsolateNames::of(&self.gc_heap).index_atoms_addr()
    }

    /// Address of the shared one-unit Latin-1 strings generated element
    /// loads of a string read, or null before they are installed.
    #[must_use]
    pub fn jit_unit_strings_addr(&self) -> *const crate::Value {
        crate::string::JsString::unit_strings_addr(&self.gc_heap)
    }

    /// Decimal text of `f`, through the number-string cache: a number
    /// converted again while its entry stands reuses that string.
    fn cached_number_string(
        &mut self,
        f: f64,
        placement: SitePlacement,
    ) -> Result<JsString, VmError> {
        let bits = f.to_bits();
        let index = crate::string::number_strings::number_string_index(bits);
        let entry = self.number_strings.entries[index];
        if entry.bits == bits
            && let Some(string) = entry.string.as_string(&self.gc_heap)
        {
            return Ok(string);
        }
        let mut text = [0u8; number::ecma::ECMA_BUF_LEN];
        let decimal = self.number_strings.decimal_text(f);
        let len = decimal.len();
        text[..len].copy_from_slice(decimal);
        let mut roots = crate::string::no_extra_roots;
        let string =
            JsString::from_latin1_at(&text[..len], &mut self.gc_heap, placement, &mut roots)
                .map_err(crate::oom_to_vm)?;
        self.number_strings.entries[index] = crate::string::number_strings::NumberStringEntry {
            bits,
            string: Value::string(string),
        };
        Ok(string)
    }

    /// Decimal string of a Number as generated code looks it up: an
    /// int32-tagged small integer by value, every other Number by its bits.
    pub(crate) fn generated_number_string(&mut self, value: Value) -> Result<JsString, VmError> {
        if let Some(i) = value.as_i32()
            && let Some(string) = self.small_int_string(i)?
        {
            return Ok(string);
        }
        let f = value.as_number().ok_or(VmError::InvalidOperand)?.as_f64();
        self.cached_number_string(f, SitePlacement::Young(0))
    }

    /// Decimal string for a small non-negative integer, served from the
    /// `SmallStrings`-style cache. Allocates and caches on first use; returns
    /// the shared immutable handle thereafter. `None` for inputs outside
    /// `0..SMALL_INT_STRING_CACHE` (the caller falls back to `number_to_string`).
    pub(crate) fn small_int_string(&mut self, i: i32) -> Result<Option<JsString>, VmError> {
        if !(0..Self::SMALL_INT_STRING_CACHE).contains(&i) {
            return Ok(None);
        }
        if let Some(cached) = self.number_strings.small[i as usize].as_string(&self.gc_heap) {
            return Ok(Some(cached));
        }
        let s = number::ecma::number_to_string(f64::from(i), &mut self.gc_heap)
            .map_err(VmError::from)?;
        self.number_strings.small[i as usize] = Value::string(s);
        Ok(Some(s))
    }

    /// `ToString` of a primitive operand for string concatenation, routing small
    /// non-negative integers through the [`Self::small_int_string`] cache to
    /// avoid re-allocating their decimal text on every concatenation.
    /// A number's fresh decimal text is placed for the concatenation's site,
    /// which the result will retain.
    pub(crate) fn js_string_for_concat(
        &mut self,
        value: Value,
        placement: SitePlacement,
    ) -> Result<JsString, VmError> {
        if let Some(n) = value.as_number() {
            let f = n.as_f64();
            if f >= 0.0
                && f < Self::SMALL_INT_STRING_CACHE as f64
                && f.fract() == 0.0
                && let Some(s) = self.small_int_string(f as i32)?
            {
                return Ok(s);
            }
            return self.cached_number_string(f, placement);
        }
        conversion::to_js_string_primitive(&value, self.gc_heap_mut())
    }

    /// One-allocation concat for `<short flat latin1 string> + <int32>` and its
    /// mirror — the common key-building shape (`"k" + n`). Formats the integer's
    /// ASCII digits straight into a single flat latin1 result, skipping the
    /// throwaway number string, the cons rope, and the flatten the general path
    /// would build. Returns `None` when the operands are not that shape (the
    /// caller takes the general concat path). Only exact int32-tagged operands
    /// qualify, so `ToString` semantics are unchanged. No rooting is needed: the
    /// string's bytes are copied before the result allocation and the integer is
    /// not a heap value.
    pub(crate) fn try_concat_string_int32(
        &mut self,
        lhs: Value,
        rhs: Value,
        placement: SitePlacement,
    ) -> Option<Result<Value, otter_gc::OutOfMemory>> {
        let (handle, n, number_first) = match (
            lhs.as_string(&self.gc_heap),
            rhs.as_i32(),
            lhs.as_i32(),
            rhs.as_string(&self.gc_heap),
        ) {
            (Some(string), Some(n), _, _) => (string.handle(), n, false),
            (_, _, Some(n), Some(string)) => (string.handle(), n, true),
            _ => return None,
        };
        let mut string_bytes = [0u8; 32];
        let string_len = crate::string::gc_body::read_short_flat_latin1(
            &self.gc_heap,
            handle,
            &mut string_bytes,
        )?;
        let mut digits = [0u8; crate::number::integer_fast::I32_BUF_LEN];
        let digit_len = crate::number::integer_fast::format_i32(n, &mut digits);
        let mut out = [0u8; 32 + crate::number::integer_fast::I32_BUF_LEN];
        let (first, second): (&[u8], &[u8]) = if number_first {
            (&digits[..digit_len], &string_bytes[..string_len])
        } else {
            (&string_bytes[..string_len], &digits[..digit_len])
        };
        out[..first.len()].copy_from_slice(first);
        out[first.len()..first.len() + second.len()].copy_from_slice(second);
        let total = first.len() + second.len();
        let mut roots = crate::string::no_extra_roots;
        Some(
            JsString::from_latin1_at(&out[..total], &mut self.gc_heap, placement, &mut roots)
                .map(Value::string),
        )
    }
}
