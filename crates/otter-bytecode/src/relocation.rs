//! Place bytecode tables in a graph or a VM code space.
//!
//! # Contents
//! - [BytecodeModule::append_fragment] moves a local module into link order.
//! - [BytecodeModule::rebase_functions] translates all absolute function IDs.
//!
//! # Invariants
//! Graph linking patches local pool references and binds request constants
//! to canonical URL strings during the function-id relocation pass.
//! Code-space rebasing leaves words and retained function proofs untouched.
//! Failed relocation drops the incoming module before appending any records.
//!
//! # See also
//! - [crate::VerifiedBytecodeModule::rebase_to]
//! - [crate::FunctionCode]

use crate::{BytecodeModule, Constant, Function, ModuleInit};

/// Failure to place a module or one of its fragments in a new index space.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum BytecodeRebaseError {
    /// A fragment must contain only source-local tables.
    InvalidFragment,
    /// The resulting pool cannot be addressed by wordcode.
    PoolOverflow,
    /// A relocated operand is missing or outside the fragment's pool.
    InvalidOperand {
        /// Logical instruction position.
        pc: usize,
        /// Operand position in the instruction.
        index: usize,
    },
    /// Detaching a shared wordcode body failed.
    Allocation(otter_resource::ResourceError),
    /// The new dense function-id range does not fit in `u32`.
    FunctionRangeOverflow {
        /// Requested first function id.
        base: u32,
        /// Function-table length.
        function_count: usize,
    },
    /// An ID is outside the original function table.
    FunctionIdOutsideRange {
        /// Record family being translated.
        record: &'static str,
        /// Encoded function id.
        function_id: u32,
        /// Inclusive original first id.
        function_base: u32,
        /// Exclusive original last id.
        function_end: u32,
    },
}

impl std::fmt::Display for BytecodeRebaseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidFragment => {
                f.write_str("expected an unlinked module with a main function")
            }
            Self::PoolOverflow => f.write_str("linked constant or template pool exceeds u32"),
            Self::InvalidOperand { pc, index } => {
                write!(f, "invalid pool operand {index} at instruction {pc}")
            }
            Self::Allocation(error) => error.fmt(f),
            Self::FunctionRangeOverflow {
                base,
                function_count,
            } => write!(
                f,
                "function range from base {base} with {function_count} entries exceeds u32"
            ),
            Self::FunctionIdOutsideRange {
                record,
                function_id,
                function_base,
                function_end,
            } => write!(
                f,
                "{record} function id {function_id} is outside {function_base}..{function_end}"
            ),
        }
    }
}

impl std::error::Error for BytecodeRebaseError {}

impl BytecodeModule {
    /// Append a source and register its optional initializer.
    /// The graph owner orders sources and sorts the completed lookup tables.
    ///
    /// # Errors
    /// Rejects invalid local references and tables too large for wordcode.
    pub fn append_fragment(
        &mut self,
        url: String,
        mut fragment: Self,
    ) -> Result<(), BytecodeRebaseError> {
        use BytecodeRebaseError as Error;
        let has_code = !fragment.functions.is_empty();
        if (!has_code && (!fragment.constants.is_empty() || !fragment.template_sites.is_empty()))
            || !fragment.module_inits.is_empty()
            || !fragment.lazy_environments.is_empty()
        {
            return Err(Error::InvalidFragment);
        }
        let base =
            u32::try_from(self.functions.len()).map_err(|_| Error::FunctionRangeOverflow {
                base: 0,
                function_count: self.functions.len(),
            })?;
        let pool = |start: usize, len: usize| {
            let end = start.checked_add(len).ok_or(Error::PoolOverflow)?;
            let end = u32::try_from(end).map_err(|_| Error::PoolOverflow)?;
            Ok(start as u32..end)
        };
        let constants = pool(self.constants.len(), fragment.constants.len())?;
        let templates = pool(self.template_sites.len(), fragment.template_sites.len())?;
        fragment.rebase_functions(0, base, |function| {
            if function.module_url.is_empty() {
                function.module_url = url.as_str().into();
            }
            function.code.relocate_pools(&constants, &templates)
        })?;

        self.constants.append(&mut fragment.constants);
        self.template_sites.append(&mut fragment.template_sites);
        self.functions.append(&mut fragment.functions);
        self.module_resolutions
            .append(&mut fragment.module_resolutions);
        self.module_inits.push(ModuleInit {
            url,
            function_id: has_code.then_some(base),
        });
        Ok(())
    }

    pub(crate) fn rebase_functions(
        &mut self,
        old: u32,
        new: u32,
        mut visit: impl FnMut(&mut Function) -> Result<(), BytecodeRebaseError>,
    ) -> Result<(), BytecodeRebaseError> {
        let function_count = self.functions.len();
        let overflow = |base| BytecodeRebaseError::FunctionRangeOverflow {
            base,
            function_count,
        };
        let count = u32::try_from(function_count).map_err(|_| overflow(new))?;
        new.checked_add(count).ok_or_else(|| overflow(new))?;
        let end = old.checked_add(count).ok_or_else(|| overflow(old))?;
        let shift = |id: &mut u32, record| {
            if !(old..end).contains(id) {
                return Err(BytecodeRebaseError::FunctionIdOutsideRange {
                    record,
                    function_id: *id,
                    function_base: old,
                    function_end: end,
                });
            }
            *id = new + (*id - old);
            Ok(())
        };
        for function in &mut self.functions {
            shift(&mut function.id, "function")?;
            for site in &mut function.class_hint_sites {
                shift(&mut site.class_function_id, "class hint")?;
            }
            visit(function)?;
        }
        // Bind URL operands in the existing pool relocation pass. Distinct
        // requests can converge or diverge after redirects and map changes.
        for i in 0..self.constants.len() {
            match &mut self.constants[i] {
                Constant::FunctionId { index } => shift(index, "constant")?,
                Constant::ModuleRequest { index } => {
                    let index = *index;
                    let url = self
                        .static_request(index)
                        .and_then(|edge| edge.target.as_deref())
                        .ok_or(BytecodeRebaseError::InvalidFragment)?;
                    self.constants[i] = Constant::String {
                        utf16: url.encode_utf16().collect(),
                    };
                }
                _ => {}
            }
        }
        for init in &mut self.module_inits {
            if let Some(id) = &mut init.function_id {
                shift(id, "module init")?;
            }
        }
        Ok(())
    }
}
