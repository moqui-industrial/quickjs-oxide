//! `using` and `await using` declarations, a fork addition (deviation
//! ledger, `FORK-EXPLICIT-RESOURCE-MANAGEMENT-001`).
//!
//! A scope's first declaration opens its dispose region: a new dispose
//! capability in a synthetic local, then a catch region whose control is a
//! `TryFinally`, so break, continue and return leave through the region's
//! finally subroutine exactly as they leave a `try` with a `finally`. The
//! scope's exit closes the region in the shape of `try … finally`: the
//! normal path calls the subroutine, the handler records the throw in the
//! capability and calls it, and the subroutine disposes the resources
//! (`DisposeResources`), throwing the completion when it is a throw. A
//! region holding an `await using` resource awaits each disposal in the
//! subroutine with the ordinary `Await`, one `DisposeStep` at a time.
//!
//! Control enters a statement list only at its top, so the region can open
//! at the declaration; `using` directly in a case clause is an early error.

use crate::engine::api::error::Error;
use crate::engine::compiler::hir::{
    ExecutionKind, HirConstant, HirOp, HirRegionKind, HirTerminator, IdentAccess, RegionId, VReg,
    VRegRange,
};
use crate::engine::compiler::lexer::{Keyword, LexicalGoal, Punctuator, TokenKind};
use crate::engine::compiler::model::bindings::SyntheticLocalKind;
use crate::engine::compiler::model::scope::ScopeId;
use crate::engine::compiler::names::NameId;
use crate::engine::compiler::parser::context::{
    BreakControlKind, DisposeRegion, OpenDisposeRegion, Parser,
};
use crate::engine::compiler::parser::diagnostics::{IdentifierContext, source_offset};
use crate::engine::value::{JsString, PrimitiveValue as Value};

impl<'source> Parser<'source> {
    /// Whether a `using` (`Some(false)`) or `await using` (`Some(true)`)
    /// declaration starts here: `using` and then, on the same line, a
    /// binding identifier; `await` (the keyword, in an async body) before
    /// it, on the same line. In a for-in/of head (`for_head`), `using of`
    /// stays the identifier `using`.
    pub(in crate::engine::compiler) fn using_declaration_ahead(
        &self,
        for_head: bool,
    ) -> Result<Option<bool>, Error> {
        let is_async = match &self.current().kind {
            TokenKind::Identifier(identifier) if self.is_unescaped_name(identifier, "using") => {
                false
            }
            TokenKind::Keyword(Keyword::Await)
                if matches!(
                    self.current_ir().execution_kind,
                    ExecutionKind::Async | ExecutionKind::AsyncGenerator
                ) && self.current_ir().context.in_function_body =>
            {
                true
            }
            _ => return Ok(None),
        };
        let mut lexer = self.lexer.clone();
        lexer.seek(self.current().span.end);
        if is_async {
            let Ok(using) = self.probe_token(&mut lexer, LexicalGoal::Div) else {
                return Ok(None);
            };
            if using.line_terminator_before
                || !matches!(&using.kind, TokenKind::Identifier(identifier)
                    if self.is_unescaped_name(identifier, "using"))
            {
                return Ok(None);
            }
        }
        // A token that does not lex is left to the real parser's goal and
        // diagnostic.
        let Ok(name) = self.probe_token(&mut lexer, LexicalGoal::Div) else {
            return Ok(None);
        };
        if name.line_terminator_before {
            return Ok(None);
        }
        let TokenKind::Identifier(identifier) = &name.kind else {
            return Ok(None);
        };
        if for_head && !is_async && self.is_unescaped_name(identifier, "of") {
            return Ok(None);
        }
        Ok(Some(is_async))
    }

    /// A `using` or `await using` declaration statement in a statement list.
    pub(in crate::engine::compiler) fn parse_using_statement(
        &mut self,
        is_async: bool,
    ) -> Result<(), Error> {
        self.parse_using_declarations(is_async)?;
        self.consume_statement_terminator()
    }

    /// `using BindingList` (or `await using BindingList`) with the current
    /// `in` mode: each binding is initialized, then its value is added to
    /// the scope's dispose capability before the binding is.
    pub(in crate::engine::compiler) fn parse_using_declarations(
        &mut self,
        is_async: bool,
    ) -> Result<(), Error> {
        if is_async {
            self.advance()?;
        }
        self.advance()?;
        let local = self.open_dispose_region(is_async)?;
        loop {
            let name_span = self.current().span;
            let name = self.parse_using_binding_identifier()?;
            let initializer_span = self.current().span;
            if !self.consume_punctuator(Punctuator::Equal)? {
                return Err(Error::syntax(
                    "missing initializer for using declaration",
                    self.current().span,
                ));
            }
            let site = source_offset(initializer_span)?;
            self.parse_assignment()?;
            let value = self.pop_val()?;
            if let Some(definition) = self.take_anonymous_function_definition() {
                let name_constant = self.add_constant(HirConstant::Primitive(Value::String(
                    JsString::try_from_utf8(self.names.name(name))?,
                )))?;
                self.emit_anonymous_set_name_fixed(definition, value, name_constant)?;
            }
            let capability = self.dispose_capability(local);
            self.emit_void_at(
                HirOp::DisposeAdd {
                    value,
                    capability,
                    is_async,
                },
                None,
            );
            let scope = self.current_ir().context.current_scope;
            self.emit_ident_write(
                name,
                name_span,
                scope,
                IdentAccess::Initialize,
                value,
                Some(site),
            )?;
            if !self.consume_punctuator(Punctuator::Comma)? {
                break;
            }
        }
        Ok(())
    }

    /// The BindingIdentifier of a `using` binding, registered as a constant
    /// lexical binding of the current scope. Binding patterns are early
    /// errors.
    pub(in crate::engine::compiler) fn parse_using_binding_identifier(
        &mut self,
    ) -> Result<NameId, Error> {
        let token = *self.current();
        let TokenKind::Identifier(identifier) = token.kind else {
            return Err(self.syntax_here("variable name expected"));
        };
        self.validate_identifier_reservation(
            &identifier,
            token.span,
            self.current_ir().strict,
            IdentifierContext::Variable,
        )?;
        if self.identical_name(&identifier, "let") {
            return Err(Error::syntax(
                "'let' is not a valid lexical identifier",
                token.span,
            ));
        }
        let name = self.intern_identifier(&identifier);
        let strict = self.current_ir().strict;
        self.advance()?;
        if strict && matches!(self.names.name(name), "eval" | "arguments") {
            return Err(Error::syntax(
                "invalid variable name in strict mode",
                self.current().span,
            ));
        }
        self.register_lexical_binding(name, token.span, self.current().span, true, false)?;
        Ok(name)
    }

    /// The `for (using x of …)` head binding, in the assignment fragment
    /// with the iterated value `item`: each iteration gets a new capability,
    /// then the value is added and the binding initialized. The region's
    /// catch follows the fragment ([`Self::enter_for_of_dispose_region`]).
    pub(in crate::engine::compiler) fn parse_for_of_using_binding(
        &mut self,
        item: VReg,
        is_async: bool,
    ) -> Result<(), Error> {
        if is_async {
            self.advance()?;
        }
        self.advance()?;
        let name_span = self.current().span;
        let name = self.parse_using_binding_identifier()?;
        let local = self.begin_dispose_region(is_async)?;
        let capability = self.dispose_capability(local);
        self.emit_void_at(
            HirOp::DisposeAdd {
                value: item,
                capability,
                is_async,
            },
            None,
        );
        let scope = self.current_ir().context.current_scope;
        self.emit_ident_write(
            name,
            name_span,
            scope,
            IdentAccess::Initialize,
            item,
            Some(source_offset(name_span)?),
        )
    }

    /// The local of the current scope's dispose region, opening the region
    /// at its first declaration.
    fn open_dispose_region(&mut self, is_async: bool) -> Result<u16, Error> {
        let scope = self.current_ir().context.current_scope;
        if let Some(region) = self.current_ir_mut().context.dispose_regions.last_mut()
            && region.scope == scope
        {
            region.is_async |= is_async;
            return Ok(region.local);
        }
        let local = self.begin_dispose_region(is_async)?;
        self.enter_dispose_region()?;
        Ok(local)
    }

    /// A new region of the current scope: a fresh capability in its local.
    fn begin_dispose_region(&mut self, is_async: bool) -> Result<u16, Error> {
        let function = &mut self.functions[self.current_function];
        let local =
            function.add_synthetic_local(SyntheticLocalKind::DisposeCapability, &mut self.names)?;
        let (_, capability) = self.emit_val_op_at(HirOp::DisposeNew, None);
        self.emit_void_at(
            HirOp::PutLocal {
                local,
                val: capability,
                check: false,
            },
            None,
        );
        let context = &mut self.current_ir_mut().context;
        let scope = context.current_scope;
        context.dispose_regions.push(DisposeRegion {
            scope,
            local,
            is_async,
            open: None,
        });
        Ok(local)
    }

    /// The capability in its region's local.
    fn dispose_capability(&mut self, local: u16) -> VReg {
        self.emit_val_op_at(
            HirOp::GetLocal {
                local,
                check: false,
            },
            None,
        )
        .1
    }

    /// Moves emission into a new catch region of the innermost dispose
    /// region, under its `TryFinally` control.
    fn enter_dispose_region(&mut self) -> Result<(), Error> {
        let outer_region = self.current_region();
        let handler = self.alloc_block_in(outer_region);
        let exception = self.current_ir_mut().hir.add_block_param(handler);
        let catch_region = self.current_ir_mut().hir.push_region(
            outer_region,
            HirRegionKind::Catch { handler },
            None,
        );
        let subroutine = self.alloc_block_in(outer_region);
        let (ret_var, ret_fresh) = self.acquire_ret_var()?;
        let body = self.alloc_block_in(catch_region);
        self.seal_with_goto(body, &[]);
        self.switch_to_block(body);
        self.push_try_finally_control(outer_region, Some((subroutine, ret_var)));
        self.current_ir_mut()
            .context
            .dispose_regions
            .last_mut()
            .ok_or_else(|| Error::internal("dispose region disappeared"))?
            .open = Some(OpenDisposeRegion {
            outer_region,
            handler,
            exception,
            subroutine,
            ret_var,
            ret_fresh,
        });
        Ok(())
    }

    /// Whether the innermost region is the head region of the for-of scope
    /// `scope`, its catch region not yet entered.
    pub(in crate::engine::compiler) fn pending_for_of_dispose_region(
        &self,
        scope: ScopeId,
    ) -> bool {
        self.current_ir()
            .context
            .dispose_regions
            .last()
            .is_some_and(|region| region.scope == scope && region.open.is_none())
    }

    /// Before a for-of body, inside the loop's own control: the catch region
    /// of the head's binding, through the body.
    pub(in crate::engine::compiler) fn enter_for_of_dispose_region(&mut self) -> Result<(), Error> {
        self.enter_dispose_region()
    }

    /// Closes the dispose region of `scope`, if it has one, at the scope's
    /// normal exit.
    pub(in crate::engine::compiler) fn close_dispose_region(
        &mut self,
        scope: ScopeId,
    ) -> Result<(), Error> {
        let regions = &mut self.current_ir_mut().context.dispose_regions;
        if regions.last().is_none_or(|region| region.scope != scope) {
            return Ok(());
        }
        let region = regions
            .pop()
            .ok_or_else(|| Error::internal("dispose region disappeared"))?;
        let open = region
            .open
            .ok_or_else(|| Error::internal("dispose region was never entered"))?;
        if self.pop_break_control()?.kind != BreakControlKind::TryFinally {
            return Err(Error::internal("using scope lost its finally control"));
        }

        // Normal completion: out of the catch region, then the subroutine.
        let exit = self.alloc_block_in(open.outer_region);
        let after = self.alloc_block_in(open.outer_region);
        self.seal_with_goto(exit, &[]);
        self.switch_to_block(exit);
        let gosub = |ret_block| HirTerminator::Gosub {
            target: open.subroutine,
            ret_var: open.ret_var,
            ret_block,
        };
        self.terminate(gosub(after), None);

        // Throw completion. The subroutine throws the recorded completion,
        // so the rethrow after it is never reached.
        self.switch_to_block(open.handler);
        let capability = self.dispose_capability(region.local);
        self.emit_void_at(
            HirOp::DisposeRecordError {
                error: open.exception,
                capability,
            },
            None,
        );
        let rethrow = self.alloc_block_in(open.outer_region);
        self.terminate(gosub(rethrow), None);
        self.switch_to_block(rethrow);
        self.terminate(HirTerminator::Throw(open.exception), None);

        self.switch_to_block(open.subroutine);
        if region.is_async {
            self.emit_async_disposal(region.local, open.outer_region);
        } else {
            let capability = self.dispose_capability(region.local);
            self.emit_void_at(HirOp::DisposeSync(capability), None);
        }
        self.terminate(
            HirTerminator::Ret {
                ret_var: open.ret_var,
            },
            None,
        );
        self.release_ret_var(open.ret_var, true, open.ret_fresh);

        self.switch_to_block(after);
        Ok(())
    }

    /// `DisposeResources` with its awaits: each step's value is awaited in a
    /// catch region whose handler records the throw.
    fn emit_async_disposal(&mut self, local: u16, outer_region: RegionId) {
        let failed = self.alloc_block_in(outer_region);
        let error = self.current_ir_mut().hir.add_block_param(failed);
        let await_region = self.current_ir_mut().hir.push_region(
            outer_region,
            HirRegionKind::Catch { handler: failed },
            None,
        );
        let step = self.alloc_block_in(await_region);
        let wait = self.alloc_block_in(await_region);
        let done = self.alloc_block_in(outer_region);
        self.seal_with_goto(step, &[]);

        self.switch_to_block(step);
        let capability = self.dispose_capability(local);
        let more_dst = self.current_ir_mut().hir.fresh_vreg();
        let (_, value) = self.emit_val_op_at(
            HirOp::DisposeStep {
                capability,
                more_dst,
            },
            None,
        );
        self.terminate(
            HirTerminator::Branch {
                cond: more_dst,
                then_block: wait,
                then_args: VRegRange::EMPTY,
                else_block: done,
                else_args: VRegRange::EMPTY,
            },
            None,
        );

        self.switch_to_block(wait);
        let _ = self.emit_val_op_at(HirOp::Await(value), None);
        self.seal_with_goto(step, &[]);

        // The awaited disposal threw.
        self.switch_to_block(failed);
        let capability = self.dispose_capability(local);
        self.emit_void_at(HirOp::DisposeRecordError { error, capability }, None);
        self.seal_with_goto(step, &[]);

        // Every resource is disposed.
        self.switch_to_block(done);
        let capability = self.dispose_capability(local);
        self.emit_void_at(HirOp::DisposeFinish(capability), None);
    }
}
