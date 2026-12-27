//! REPL and expression evaluation: evaluate, set expression, completions.

use super::{
    CompletionItem, CompletionsArguments, CompletionsResponseBody, DAP_COMPLETION_KEYWORDS,
    DEBUGGER_QUERY_WAIT_MS, DapMessage, DebugAdapter, DebugState, EvaluateArguments,
    EvaluateResponseBody, Ordering, SafeEvaluator, SetExpressionArguments,
    SetExpressionResponseBody, Value, Variable, VariableCacheKind, lock_or_recover,
    module_path_to_name, operation_broker, parse_dap_arguments, validate_safe_expression,
};
use crate::backend::EvaluateContext;
use crate::eval::{EvaluateAdmission, admit, retarget_side_effect_hint};
use crate::parse_origin::{DebuggerOutputOrigin, ParseIdentity};
use crate::value::PerlValue;
use crate::value_format::ValueFormatPolicy;
use std::sync::LazyLock;

static SAFE_EVALUATOR: LazyLock<SafeEvaluator> = LazyLock::new(SafeEvaluator::new);

use crate::backend::capabilities::{
    HOVER_UNSUPPORTED_MESSAGE, advertises_evaluate_for_hovers, refuse_hover_evaluation,
};

impl DebugAdapter {
    /// Handle evaluate request with policy validation and timeout enforcement.
    ///
    /// AC10.1: Evaluates expressions in stack frame context
    /// AC10.2: Policy validation for a non-mutating subset by default
    /// AC10.3: Timeout enforcement (5s default, 30s hard limit)
    pub(super) fn handle_evaluate(
        &self,
        seq: i64,
        request_seq: i64,
        arguments: Option<Value>,
    ) -> DapMessage {
        let args: EvaluateArguments = match parse_dap_arguments(arguments) {
            Ok(a) => a,
            Err(message) => {
                return DapMessage::Response {
                    seq,
                    request_seq,
                    success: false,
                    command: "evaluate".to_string(),
                    body: None,
                    message: Some(message),
                };
            }
        };
        // #9573: `supportsEvaluateForHovers` is advertised false because there is
        // no pure selected-frame inspection path. Refuse hover-context evaluation
        // here — before expression screening, before the `allowSideEffects`
        // branch, before frame lookup, before any variable/result reference is
        // allocated, and before any debugger command is written — so a client
        // that ignores the advertised floor still cannot reach the raw evaluator.
        //
        // This gate is deliberately ahead of the `allowSideEffects` check: that
        // field must not be able to widen hover into REPL authority.
        // Bound to the same authority `handle_initialize` advertises, so a future
        // promotion cannot leave the capability true while this still refuses.
        if refuse_hover_evaluation(advertises_evaluate_for_hovers(), args.context.as_deref()) {
            return DapMessage::Response {
                seq,
                request_seq,
                success: false,
                command: "evaluate".to_string(),
                body: None,
                message: Some(HOVER_UNSUPPORTED_MESSAGE.to_string()),
            };
        }

        // One typed presentation policy for this response (#9588): projected
        // from the typed facts retained at read-back, never by reparsing the
        // display string, and never affecting the evaluation itself.
        let format_policy = ValueFormatPolicy::from_options(args.format.as_ref());

        {
            let expression = &args.expression;

            if expression.is_empty() {
                return DapMessage::Response {
                    seq,
                    request_seq,
                    success: false,
                    command: "evaluate".to_string(),
                    body: None,
                    message: Some("Empty expression".to_string()),
                };
            }

            // Security: Reject expressions with newlines to prevent command injection
            if expression.contains('\n') || expression.contains('\r') {
                return DapMessage::Response {
                    seq,
                    request_seq,
                    success: false,
                    command: "evaluate".to_string(),
                    body: None,
                    message: Some("Expression cannot contain newlines".to_string()),
                };
            }

            // AC10.2: Policy validation for a non-mutating subset by default.
            // This is admission control, not a real sandbox.
            //
            // #9385: the custom `allowSideEffects` flag is only honored for the
            // explicit `repl` context. Watch, hover, variables, an unrecognized
            // label, and an absent context are read-oriented paths the editor
            // drives without a deliberate user action, so they can never be
            // widened into arbitrary Perl execution by the flag. The decision is
            // taken here, before any debugger command is constructed, so a
            // refusal is never preceded by a debugger write.
            let allow_side_effects = args.allow_side_effects.unwrap_or(false);
            let context = args.context.as_deref().map(EvaluateContext::from_dap_label);
            let admission = admit(context.as_ref(), allow_side_effects, self.repl_trust());

            if let Some(refusal) = admission.refusal_message() {
                return DapMessage::Response {
                    seq,
                    request_seq,
                    success: false,
                    command: "evaluate".to_string(),
                    body: None,
                    message: Some(refusal),
                };
            }

            // Screen the expression unless the trusted REPL boundary admitted it.
            if admission == EvaluateAdmission::Screened {
                if let Some(error) = validate_safe_expression(expression) {
                    return DapMessage::Response {
                        seq,
                        request_seq,
                        success: false,
                        command: "evaluate".to_string(),
                        body: None,
                        message: Some(retarget_side_effect_hint(error, context.as_ref())),
                    };
                }

                // Re-run through microcrate validator to keep evaluation policy aligned
                // with shared DAP security logic.
                if let Err(error) = SAFE_EVALUATOR.validate(expression) {
                    return DapMessage::Response {
                        seq,
                        request_seq,
                        success: false,
                        command: "evaluate".to_string(),
                        body: None,
                        message: Some(retarget_side_effect_hint(
                            error.to_string(),
                            context.as_ref(),
                        )),
                    };
                }
            }
        }

        // Validate frameId when provided: the frame must exist in the current session and
        // the session must be stopped.  frameId = None means "no frame context" — skip.
        let frame_binding = if let Some(requested_frame_id) = args.frame_id {
            let session_guard = lock_or_recover(&self.session, "debug_adapter.session");
            match *session_guard {
                None => {
                    return DapMessage::Response {
                        seq,
                        request_seq,
                        success: false,
                        command: "evaluate".to_string(),
                        body: None,
                        message: Some("No debugger session".to_string()),
                    };
                }
                Some(ref session) => {
                    if session.state != DebugState::Stopped {
                        return DapMessage::Response {
                            seq,
                            request_seq,
                            success: false,
                            command: "evaluate".to_string(),
                            body: None,
                            message: Some(
                                "Cannot evaluate in frame context: session is not stopped"
                                    .to_string(),
                            ),
                        };
                    }
                    let frame_found =
                        session.stack_frames.iter().any(|f| i64::from(f.id) == requested_frame_id);
                    if !frame_found {
                        return DapMessage::Response {
                            seq,
                            request_seq,
                            success: false,
                            command: "evaluate".to_string(),
                            body: None,
                            message: Some(format!(
                                "Frame not found: frameId {requested_frame_id} does not match any \
                                 current stack frame"
                            )),
                        };
                    }
                    Some((
                        session.stopped_generation,
                        self.operation_broker.current_session_generation(),
                    ))
                }
            }
        } else {
            None
        };

        let expression = &args.expression;
        // Perl's debugger treats leading digits followed by whitespace as x's max-depth
        // argument. A unary plus preserves numeric expressions while leaving other REPL
        // syntax unchanged.
        let numeric_prefix =
            if expression.trim_start().starts_with(|character: char| character.is_ascii_digit()) {
                "+"
            } else {
                ""
            };

        // AC10.3: Get timeout configuration (5s default, 30s hard limit)
        let timeout_ms = Self::debugger_timeout_budget_ms(5000) as u32;

        // Send evaluation command to debugger
        let output_frame_markers = if let Some(ref mut session) =
            *lock_or_recover(&self.session, "debug_adapter.session")
        {
            if let Some(stdin) = session.process.stdin.as_mut() {
                // Frame debugger output so evaluate parsing only considers this request's output.
                // perl5db's dumper writes a string holding a newline literally
                // across several lines, and the framed reader keeps lines only,
                // so the value arrived cut to its last fragment (#19900). For
                // this one `x`, the dumper's `"` mode writes every control
                // character as an escape, keeping each element on one line;
                // the previous mode is restored right after.
                let commands = vec![
                    Self::EVALUATE_DUMP_TICK_SET.to_string(),
                    format!("x {numeric_prefix}{expression}"),
                    Self::EVALUATE_DUMP_TICK_RESTORE.to_string(),
                ];
                let query = match frame_binding {
                    Some((generation, session_generation))
                        if session.state == DebugState::Stopped
                            && session.stopped_generation == generation
                            && self.operation_broker.current_session_generation()
                                == session_generation =>
                    {
                        self.send_framed_debugger_query_bound_for_request(
                            stdin,
                            &commands,
                            u64::from(timeout_ms),
                            Some(generation),
                            Some(session_generation),
                            request_seq,
                        )
                    }
                    Some(_) => Err("evaluate frame became stale before debugger write".to_string()),
                    None => self.send_framed_debugger_query_bound_for_request(
                        stdin,
                        &commands,
                        u64::from(timeout_ms),
                        None,
                        None,
                        request_seq,
                    ),
                };
                match query {
                    Ok((operation, begin, end)) => Some((operation, begin, end)),
                    Err(error) => {
                        return DapMessage::Response {
                            seq,
                            request_seq,
                            success: false,
                            command: "evaluate".to_string(),
                            body: None,
                            message: Some(format!("Failed to send evaluate command: {error}")),
                        };
                    }
                }
            } else {
                return DapMessage::Response {
                    seq,
                    request_seq,
                    success: false,
                    command: "evaluate".to_string(),
                    body: None,
                    message: Some("No debugger session active".to_string()),
                };
            }
        } else if let Some(pid) = *lock_or_recover(&self.attached_pid, "debug_adapter.attached_pid")
        {
            return DapMessage::Response {
                seq,
                request_seq,
                success: false,
                command: "evaluate".to_string(),
                body: None,
                message: Some(format!(
                    "Evaluate is unavailable for processId attach (PID {pid}) without an active debugger transport"
                )),
            };
        } else {
            return DapMessage::Response {
                seq,
                request_seq,
                success: false,
                command: "evaluate".to_string(),
                body: None,
                message: Some("No debugger session".to_string()),
            };
        };

        let framed_terminal = output_frame_markers.as_ref().map(|(operation, begin, end)| {
            self.await_framed_debugger_output_for_operation(operation, begin, end)
        });
        let terminal_error = |message: String| DapMessage::Response {
            seq,
            request_seq,
            success: false,
            command: "evaluate".to_string(),
            body: None,
            message: Some(message),
        };
        let framed_lines = match framed_terminal {
            Some(operation_broker::BrokerTerminal::Completed(lines)) => Some(lines),
            Some(operation_broker::BrokerTerminal::StaleGeneration) => {
                return terminal_error(
                    "Evaluation became stale before its response arrived".to_string(),
                );
            }
            Some(operation_broker::BrokerTerminal::Cancelled) => {
                return terminal_error(
                    "Evaluation was cancelled before its response arrived".to_string(),
                );
            }
            Some(operation_broker::BrokerTerminal::SessionGone(reason)) => {
                return terminal_error(format!(
                    "Evaluation could not complete because the debugger session ended ({reason})"
                ));
            }
            Some(operation_broker::BrokerTerminal::Rejected(reason)) => {
                return terminal_error(format!("Debugger rejected evaluate: {reason}"));
            }
            Some(operation_broker::BrokerTerminal::TransportFailure(reason)) => {
                return terminal_error(format!(
                    "Debugger transport failed during evaluate: {reason}"
                ));
            }
            Some(operation_broker::BrokerTerminal::ProtocolFailure(reason)) => {
                return terminal_error(format!(
                    "Debugger protocol failed during evaluate: {reason}"
                ));
            }
            Some(operation_broker::BrokerTerminal::Acknowledged) => {
                return terminal_error(
                    "Debugger acknowledged evaluate without a response".to_string(),
                );
            }
            Some(operation_broker::BrokerTerminal::TimedOut) | None => None,
        };

        if let Some(lines) = framed_lines.as_ref()
            && let Some(error_line) = Self::parse_evaluate_error_from_lines(lines)
        {
            return DapMessage::Response {
                seq,
                request_seq,
                success: false,
                command: "evaluate".to_string(),
                body: None,
                message: Some(error_line),
            };
        }

        let parsed = if let Some(lines) = framed_lines.as_ref() {
            // This handler queried `x`, which renders a numbered dump (`0  5`,
            // one `N  ` line per element). Strip the dump scaffolding into the
            // single value text the response should present first; the generic
            // line parse stays the fallback for anything that is not a dump
            // (#17244). The setExpression read-back path sends `p`, whose
            // unquoted output can legitimately look dump-shaped, so it must
            // not go through this reshape.
            Self::parse_evaluate_result_from_x_dump(lines)
                .map(|(value, type_name)| (value, type_name, None))
                .or_else(|| {
                    Self::parse_evaluate_result_from_lines(
                        lines,
                        expression,
                        true,
                        DebuggerOutputOrigin::DebuggerControlPayload,
                        ParseIdentity::new().with_operation_id_from_i64(request_seq),
                    )
                })
        } else {
            self.parse_evaluate_result_from_output(expression)
        };

        let Some((default_result, result_type, typed)) = parsed else {
            return DapMessage::Response {
                seq,
                request_seq,
                success: false,
                command: "evaluate".to_string(),
                body: None,
                message: Some(format!(
                    "evaluate timed out after {timeout_ms}ms while evaluating `{expression}`"
                )),
            };
        };

        if frame_binding
            .is_some_and(|(expected, _)| self.current_stopped_generation() != Some(expected))
        {
            return DapMessage::Response {
                seq,
                request_seq,
                success: false,
                command: "evaluate".to_string(),
                body: None,
                message: Some(
                    "Evaluation became stale after the stopped frame changed".to_string(),
                ),
            };
        }

        // The cached placeholder keeps the policy-neutral rendering plus typed
        // facts, so a later `variables` expansion projects under its own
        // request's format (#9588). The response result is projected under
        // this request's policy.
        let variables_reference = if let Some((expected, expected_session)) = frame_binding {
            match self.allocate_evaluate_result_ref_bound(
                expression,
                &default_result,
                &result_type,
                typed.clone(),
                expected,
                expected_session,
            ) {
                Ok(reference) => reference,
                Err(()) => {
                    return DapMessage::Response {
                        seq,
                        request_seq,
                        success: false,
                        command: "evaluate".to_string(),
                        body: None,
                        message: Some(
                            "Evaluation became stale before its result could be retained"
                                .to_string(),
                        ),
                    };
                }
            }
        } else {
            self.allocate_evaluate_result_ref(
                expression,
                &default_result,
                &result_type,
                typed.clone(),
            )
        };
        let eval_body = EvaluateResponseBody {
            result: format_policy.project_display(&default_result, typed.as_ref()),
            type_: Some(result_type),
            variables_reference,
        };

        DapMessage::Response {
            seq,
            request_seq,
            success: true,
            command: "evaluate".to_string(),
            body: serde_json::to_value(&eval_body).ok(),
            message: None,
        }
    }

    /// Debugger line that switches perl5db's dumper (`dumpvar.pl`) to its
    /// double-quote mode for the next `x`, remembering the user's settings.
    /// `unctrl` is forced to `quote` as well: with `o quote='` it is `unctrl`,
    /// which writes a newline as the text `^J` that cannot be told apart.
    ///
    /// It also takes out the program's `$SIG{__DIE__}` handler: an expression
    /// that fails is no failure of the program, whose handler might print or
    /// exit.
    pub(super) const EVALUATE_DUMP_TICK_SET: &'static str = concat!(
        "$DB::dap_saved_tick = $dumpvar::tick; $DB::dap_saved_unctrl = $dumpvar::unctrl; ",
        "$dumpvar::tick = '\"'; $dumpvar::unctrl = 'quote'; ",
        "$DB::dap_saved_die = $SIG{__DIE__}; $SIG{__DIE__} = 'DEFAULT'"
    );
    /// Debugger line that restores the dumper settings saved by
    /// [`Self::EVALUATE_DUMP_TICK_SET`] (the dumper's defaults if none). A
    /// setting the evaluated expression itself changed is kept.
    pub(super) const EVALUATE_DUMP_TICK_RESTORE: &'static str = concat!(
        "$dumpvar::tick = defined $DB::dap_saved_tick ? $DB::dap_saved_tick : 'auto' ",
        "if defined $dumpvar::tick && $dumpvar::tick eq '\"'; ",
        "$dumpvar::unctrl = defined $DB::dap_saved_unctrl ? $DB::dap_saved_unctrl : 'quote' ",
        "if defined $dumpvar::unctrl && $dumpvar::unctrl eq 'quote'; ",
        "if (defined $SIG{__DIE__} && !ref $SIG{__DIE__} && $SIG{__DIE__} eq 'DEFAULT') { ",
        "if (defined $DB::dap_saved_die) { $SIG{__DIE__} = $DB::dap_saved_die } ",
        "else { delete $SIG{__DIE__} } }"
    );

    /// Handle setExpression request
    ///
    /// Assigns a value to an arbitrary Perl l-value expression using the debugger.
    /// Similar to setVariable but accepts full expressions (e.g. `$hash{key}`,
    /// `$array[0]`, `$obj->{field}`) rather than just simple variable names.
    pub(super) fn handle_set_expression(
        &self,
        seq: i64,
        request_seq: i64,
        arguments: Option<Value>,
    ) -> DapMessage {
        let args: SetExpressionArguments = match parse_dap_arguments(arguments) {
            Ok(a) => a,
            Err(message) => {
                return DapMessage::Response {
                    seq,
                    request_seq,
                    success: false,
                    command: "setExpression".to_string(),
                    body: None,
                    message: Some(message),
                };
            }
        };
        // #9568: `supportsSetExpression` is advertised false because there is no
        // exact current-frame l-value assignment proof yet. Refuse here — before
        // format parsing, before expression/value screening, before frame or
        // session lookup, before any debugger command is written, and before any
        // variables reference is allocated — so a client that ignores the
        // advertised floor still cannot reach the raw assignment path.
        //
        // The gate is deliberately input-independent: every request that passes
        // envelope validation receives the same deterministic refusal, whatever
        // its expression, value, frameId, or format, and no rejected request can
        // mutate debugger or session state.
        // Bound to the same authority `handle_initialize` advertises, so a future
        // promotion cannot leave the capability true while this still refuses.
        if crate::backend::capabilities::refuse_set_expression(
            crate::backend::capabilities::advertises_set_expression(),
        ) {
            return DapMessage::Response {
                seq,
                request_seq,
                success: false,
                command: "setExpression".to_string(),
                body: None,
                message: Some(
                    crate::backend::capabilities::SET_EXPRESSION_UNSUPPORTED_MESSAGE.to_string(),
                ),
            };
        }
        // `format` affects the response rendering only; the assigned data below
        // is always the admitted client `value` (#9588; #8364/#9070 own
        // admission and read-back).
        let format_policy = ValueFormatPolicy::from_options(args.format.as_ref());

        let expression = args.expression.trim().to_string();
        let value = args.value.trim().to_string();
        let expression = expression.as_str();
        let value = value.as_str();

        if expression.is_empty() {
            return DapMessage::Response {
                seq,
                request_seq,
                success: false,
                command: "setExpression".to_string(),
                body: None,
                message: Some("Missing expression".to_string()),
            };
        }

        if value.is_empty() {
            return DapMessage::Response {
                seq,
                request_seq,
                success: false,
                command: "setExpression".to_string(),
                body: None,
                message: Some("Missing value".to_string()),
            };
        }

        if expression.contains('\n')
            || expression.contains('\r')
            || value.contains('\n')
            || value.contains('\r')
        {
            return DapMessage::Response {
                seq,
                request_seq,
                success: false,
                command: "setExpression".to_string(),
                body: None,
                message: Some("Expression/value cannot contain newlines".to_string()),
            };
        }

        // Validate the EXPRESSION (LHS) — it is interpolated into a debugger
        // `p {expression} = {value}` command, so a hostile LHS such as
        // `$x; system('id')` would inject an arbitrary debugger command.
        // Reject statement separators first, then run the shared SafeEvaluator.
        if super::variables::contains_unquoted_statement_separator(expression) {
            return DapMessage::Response {
                seq,
                request_seq,
                success: false,
                command: "setExpression".to_string(),
                body: None,
                message: Some(
                    "Unsafe expression for setExpression: statement separators are not allowed"
                        .to_string(),
                ),
            };
        }

        if let Err(error) = SAFE_EVALUATOR.validate(expression) {
            return DapMessage::Response {
                seq,
                request_seq,
                success: false,
                command: "setExpression".to_string(),
                body: None,
                message: Some(format!("Unsafe expression for setExpression: {error}")),
            };
        }

        // Validate the VALUE with SafeEvaluator (the value is what gets evaluated)
        let evaluator = SafeEvaluator::new();
        if let Err(error) = evaluator.validate(value) {
            return DapMessage::Response {
                seq,
                request_seq,
                success: false,
                command: "setExpression".to_string(),
                body: None,
                message: Some(format!("Unsafe value for setExpression: {error}")),
            };
        }

        let output_frame_markers = if let Some(ref mut session) =
            *lock_or_recover(&self.session, "debug_adapter.session")
        {
            if let Some(stdin) = session.process.stdin.as_mut() {
                let commands = vec![format!("p {expression} = {value}"), format!("p {expression}")];
                match self.send_framed_debugger_query(stdin, &commands, DEBUGGER_QUERY_WAIT_MS * 8)
                {
                    Ok((operation, begin, end)) => Some((operation, begin, end)),
                    Err(error) => {
                        return DapMessage::Response {
                            seq,
                            request_seq,
                            success: false,
                            command: "setExpression".to_string(),
                            body: None,
                            message: Some(format!("Failed to send setExpression command: {error}")),
                        };
                    }
                }
            } else {
                return DapMessage::Response {
                    seq,
                    request_seq,
                    success: false,
                    command: "setExpression".to_string(),
                    body: None,
                    message: Some("No debugger session active".to_string()),
                };
            }
        } else if let Some(pid) = *lock_or_recover(&self.attached_pid, "debug_adapter.attached_pid")
        {
            return DapMessage::Response {
                seq,
                request_seq,
                success: false,
                command: "setExpression".to_string(),
                body: None,
                message: Some(format!(
                    "setExpression is unavailable for processId attach (PID {pid}) without an active debugger transport"
                )),
            };
        } else {
            return DapMessage::Response {
                seq,
                request_seq,
                success: false,
                command: "setExpression".to_string(),
                body: None,
                message: Some("No debugger session".to_string()),
            };
        };

        // Correlate the read-back against the expression being set, not an empty subject.
        // The commands sent are `p {expression} = {value}` then `p {expression}`; an empty
        // subject can never equal a parsed assignment name, and the `continue` guarding the
        // literal branch would then discard such a line outright (#7275).
        let parsed = output_frame_markers
            .as_ref()
            .and_then(|(operation, begin, end)| {
                self.capture_framed_debugger_output_for_operation(operation, begin, end)
            })
            .and_then(|lines| {
                Self::parse_evaluate_result_from_lines(
                    &lines,
                    expression,
                    true,
                    DebuggerOutputOrigin::DebuggerControlPayload,
                    ParseIdentity::new().with_operation_id_from_i64(request_seq),
                )
            });

        let Some((default_value, rendered_type, typed)) = parsed else {
            return DapMessage::Response {
                seq,
                request_seq,
                success: false,
                command: "setExpression".to_string(),
                body: None,
                message: Some(format!(
                    "setExpression read-back for `{expression}` produced no parseable output"
                )),
            };
        };

        // Response rendering only; the placeholder cache keeps the policy-neutral
        // rendering plus typed facts for later expansion requests (#9588).
        let variables_reference = self.allocate_evaluate_result_ref(
            expression,
            &default_value,
            &rendered_type,
            typed.clone(),
        );
        let body = SetExpressionResponseBody {
            value: format_policy.project_display(&default_value, typed.as_ref()),
            type_: Some(rendered_type),
            variables_reference,
        };

        DapMessage::Response {
            seq,
            request_seq,
            success: true,
            command: "setExpression".to_string(),
            body: serde_json::to_value(&body).ok(),
            message: None,
        }
    }

    /// Handle completions request — provides Perl keyword completions in the debug console.
    pub(super) fn handle_completions(
        &self,
        seq: i64,
        request_seq: i64,
        arguments: Option<Value>,
    ) -> DapMessage {
        let args: CompletionsArguments =
            match arguments.and_then(|v| serde_json::from_value(v).ok()) {
                Some(a) => a,
                None => {
                    return DapMessage::Response {
                        seq,
                        request_seq,
                        success: false,
                        command: "completions".to_string(),
                        body: None,
                        message: Some("Missing arguments".to_string()),
                    };
                }
            };

        let byte_offset = (args.column.max(0) as usize).min(args.text.len());
        // Clamp to a valid UTF-8 char boundary to avoid panics on multi-byte input.
        let mut column = byte_offset;
        while column > 0 && !args.text.is_char_boundary(column) {
            column -= 1;
        }
        let prefix = &args.text[..column];

        // Find the last word boundary to get the completion stem.
        // rfind returns a byte position; we advance past the matched char (which may be multi-byte).
        let stem = prefix
            .rmatch_indices(|c: char| !c.is_alphanumeric() && c != '_')
            .next()
            .map(|(pos, matched)| &prefix[pos + matched.len()..])
            .unwrap_or(prefix);

        let mut targets: Vec<CompletionItem> = DAP_COMPLETION_KEYWORDS
            .iter()
            .filter(|kw| stem.is_empty() || kw.starts_with(stem))
            .map(|kw| CompletionItem {
                label: (*kw).to_string(),
                type_: Some("keyword".to_string()),
                text: None,
                sort_text: None,
                detail: None,
                start: None,
                length: None,
            })
            .collect();

        // When a debug session is active, supplement with runtime data.
        let has_session = lock_or_recover(&self.session, "debug_adapter.session").is_some();

        let runtime_start = targets.len();
        if has_session {
            // Add variable names from cached session scope.
            {
                let session_guard = lock_or_recover(&self.session, "debug_adapter.session");
                if let Some(ref session) = *session_guard {
                    let mut seen = std::collections::HashSet::new();
                    for var in session.variable_cache.all_variables() {
                        if (stem.is_empty() || var.name.starts_with(stem))
                            && seen.insert(var.name.clone())
                        {
                            targets.push(CompletionItem {
                                label: var.name.clone(),
                                type_: Some("variable".to_string()),
                                text: None,
                                sort_text: None,
                                detail: None,
                                start: None,
                                length: None,
                            });
                        }
                    }
                }
            }

            // Add loaded module names from %INC.
            let modules = self.query_inc_entries();
            for (key, _path) in &modules {
                let name = module_path_to_name(key);
                if stem.is_empty() || name.starts_with(stem) {
                    targets.push(CompletionItem {
                        label: name,
                        type_: Some("module".to_string()),
                        text: None,
                        sort_text: None,
                        detail: None,
                        start: None,
                        length: None,
                    });
                }
            }

            // Sort runtime completions for deterministic output.
            targets[runtime_start..].sort_by(|a, b| a.label.cmp(&b.label));
        }

        let body = CompletionsResponseBody { targets };
        DapMessage::Response {
            seq,
            request_seq,
            success: true,
            command: "completions".to_string(),
            body: serde_json::to_value(&body).ok(),
            message: None,
        }
    }

    /// Determine whether a type name produced by the Perl debugger refers to a
    /// structured container (HASH, ARRAY, REF, blessed object, TIED).
    ///
    /// Returns `true` when the result can be further expanded via a `variables`
    /// request; `false` for scalars, integers, and plain strings.
    fn result_type_is_expandable(type_name: &str) -> bool {
        matches!(type_name, "HASH" | "ARRAY" | "REF" | "OBJECT" | "TIED")
            || type_name.contains("HASH")
            || type_name.contains("ARRAY")
    }

    /// Allocate a `variablesReference` for a structured evaluate/setExpression/setVariable
    /// result and cache a placeholder entry so a follow-up `variables` request can expand it.
    ///
    /// Returns `0` when the result type is not expandable or when no active session
    /// is available (the ref cannot be served without a cache).
    ///
    /// ## Ref-range non-collision guarantee
    ///
    /// Scope refs are `frame_id * 10 + scope_type` (scope_type in {1, 2, 3}).
    /// A frame_id of 5_000 already produces scope ref 50_001, which would collide
    /// with a naive 50_000 base offset.  This function uses a 1_000_000 base
    /// instead: `frame_id` would need to reach 100_000 to collide, which is
    /// impossible in practice and `saturating_mul` caps well before i32::MAX.
    pub(super) fn allocate_evaluate_result_ref(
        &self,
        expression: &str,
        result: &str,
        result_type: &str,
        typed: Option<PerlValue>,
    ) -> i64 {
        self.allocate_evaluate_result_ref_inner(expression, result, result_type, typed, None, None)
            .unwrap_or(0)
    }

    fn allocate_evaluate_result_ref_bound(
        &self,
        expression: &str,
        result: &str,
        result_type: &str,
        typed: Option<PerlValue>,
        expected_generation: u64,
        expected_session_generation: operation_broker::SessionGeneration,
    ) -> Result<i64, ()> {
        self.allocate_evaluate_result_ref_inner(
            expression,
            result,
            result_type,
            typed,
            Some(expected_generation),
            Some(expected_session_generation),
        )
    }

    fn allocate_evaluate_result_ref_inner(
        &self,
        expression: &str,
        result: &str,
        result_type: &str,
        typed: Option<PerlValue>,
        expected_generation: Option<u64>,
        expected_session_generation: Option<operation_broker::SessionGeneration>,
    ) -> Result<i64, ()> {
        if expected_generation.is_none() && !Self::result_type_is_expandable(result_type) {
            return Ok(0);
        }
        if let Some(ref mut session) =
            *lock_or_recover(&self.session, "debug_adapter.allocate_evaluate_result_ref")
        {
            if expected_generation.is_some_and(|expected| {
                session.state != DebugState::Stopped || session.stopped_generation != expected
            }) {
                return Err(());
            }
            let accept = || {
                if !Self::result_type_is_expandable(result_type) {
                    return 0;
                }
                let raw_counter = self.debugger_output_marker.fetch_add(1, Ordering::Relaxed);
                let counter = Self::i64_to_i32_saturating(raw_counter as i64);
                let eval_ref =
                    crate::debug_adapter::var_ref::VariableReference::EvalResult { counter }
                        .encode()
                        .unwrap_or(0);
                let placeholder = Variable {
                    name: expression.to_string(),
                    value: result.to_string(),
                    type_: Some(result_type.to_string()),
                    variables_reference: 0,
                    named_variables: None,
                    indexed_variables: None,
                    // The user-supplied expression is itself the canonical
                    // re-evaluable form per DAP §8.4 (#6050 review).
                    evaluate_name: Some(expression.to_string()),
                };
                session.variable_cache.upsert(
                    eval_ref,
                    VariableCacheKind::EvaluateResult,
                    vec![super::CachedVariable { row: placeholder, typed }],
                );
                i64::from(eval_ref)
            };
            if let Some(expected) = expected_session_generation {
                self.operation_broker.accept_if_current(expected, accept).map_err(|_| ())
            } else {
                Ok(accept())
            }
        } else if expected_generation.is_some() || expected_session_generation.is_some() {
            Err(())
        } else {
            Ok(0)
        }
    }
}

#[cfg(test)]
mod evaluate_allocation_tests {
    use super::*;
    use std::sync::Arc;

    fn frame_evaluate_test_adapter()
    -> Result<std::sync::Arc<DebugAdapter>, Box<dyn std::error::Error>> {
        use std::process::{Command, Stdio};
        let adapter = std::sync::Arc::new(DebugAdapter::new());
        adapter.seed_stopped_session_with_frames_for_test(vec![crate::types::StackFrame::new(
            7,
            "main::test",
            crate::types::Source::new("fixture.pl"),
            1,
        )]);
        let child = Command::new("perl")
            .arg("-e")
            .arg("while (<STDIN>) {}")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let old_child = {
            let mut session = lock_or_recover(&adapter.session, "test.session");
            std::mem::replace(&mut session.as_mut().ok_or("missing test session")?.process, child)
        };
        let mut old_child = old_child;
        let _ = old_child.kill();
        let _ = old_child.wait();
        Ok(adapter)
    }

    // -----------------------------------------------------------------------
    // result_type_is_expandable — cover all arms including contains-HASH/ARRAY
    // -----------------------------------------------------------------------

    #[test]
    fn expandable_exact_matches() {
        for ty in ["HASH", "ARRAY", "REF", "OBJECT", "TIED"] {
            assert!(DebugAdapter::result_type_is_expandable(ty), "{ty} should be expandable");
        }
    }

    #[test]
    fn expandable_contains_hash() {
        // Blessed objects often have type strings like "SomeClass=HASH(0x...)"
        assert!(DebugAdapter::result_type_is_expandable("SomeClass=HASH(0x1234)"));
        assert!(DebugAdapter::result_type_is_expandable("My::Module=HASH"));
    }

    #[test]
    fn expandable_contains_array() {
        assert!(DebugAdapter::result_type_is_expandable("SomeClass=ARRAY(0x1234)"));
        assert!(DebugAdapter::result_type_is_expandable("Tied=ARRAY"));
    }

    #[test]
    fn not_expandable_scalar_types() {
        for ty in ["SCALAR", "INTEGER", "FLOAT", "STRING", "UNDEF", "CODE", "IO"] {
            assert!(!DebugAdapter::result_type_is_expandable(ty), "{ty} should not be expandable");
        }
    }

    // -----------------------------------------------------------------------
    // allocate_evaluate_result_ref — no-session path (else { 0 }) is the key
    // changed line that needs coverage.  When no session is present, even an
    // expandable type must return 0.
    // -----------------------------------------------------------------------

    #[test]
    fn allocate_returns_zero_with_no_session_and_expandable_type() {
        // Without a session the else-branch returns 0 even for expandable types.
        // This covers the `else { 0 }` arm of allocate_evaluate_result_ref.
        let adapter = DebugAdapter::new();
        let ref_val = adapter.allocate_evaluate_result_ref("$h", "HASH(0x1234)", "HASH", None);
        assert_eq!(
            ref_val, 0,
            "allocate_evaluate_result_ref must return 0 when no session is present"
        );
    }

    #[test]
    fn bound_allocation_rejects_stale_stopped_generation() -> Result<(), Box<dyn std::error::Error>>
    {
        let adapter = DebugAdapter::new();
        adapter.seed_stopped_session_with_frames_for_test(Vec::new());

        let stale = adapter.allocate_evaluate_result_ref_bound(
            "$h",
            "HASH(0x1234)",
            "HASH",
            None,
            1,
            adapter.operation_broker.current_session_generation(),
        );
        if stale.is_ok() {
            return Err("stale frame results must not enter the variable cache".into());
        }
        Ok(())
    }

    #[test]
    fn bound_allocation_rejects_stale_scalar() -> Result<(), Box<dyn std::error::Error>> {
        let adapter = DebugAdapter::new();
        adapter.seed_stopped_session_with_frames_for_test(Vec::new());
        let result = adapter.allocate_evaluate_result_ref_bound(
            "$x",
            "42",
            "SCALAR",
            None,
            1,
            adapter.operation_broker.current_session_generation(),
        );
        if result.is_ok() {
            return Err(
                "stale scalar allocation must be rejected before nonexpandable return".into()
            );
        }
        Ok(())
    }

    #[test]
    fn bound_allocation_rejects_replacement_broker_generation()
    -> Result<(), Box<dyn std::error::Error>> {
        let adapter = DebugAdapter::new();
        adapter.seed_stopped_session_with_frames_for_test(Vec::new());
        let old_generation = adapter.operation_broker.current_session_generation();
        adapter.begin_session_generation_with_reason("test_replacement");
        adapter.operation_broker.open_session();
        let result = adapter.allocate_evaluate_result_ref_bound(
            "%hash",
            "{a => 1}",
            "HASH",
            None,
            0,
            old_generation,
        );
        if result.is_ok() {
            return Err("replacement broker generation must reject stale allocation".into());
        }
        let session = lock_or_recover(&adapter.session, "test.session");
        let cache_count =
            session.as_ref().ok_or("missing test session")?.variable_cache.all_variables().count();
        if cache_count != 0 {
            return Err(
                format!("stale replacement allocation populated {cache_count} entries").into()
            );
        }
        Ok(())
    }

    #[test]
    fn frame_evaluate_rejects_delayed_payload_after_stop_change()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::time::Duration;

        let adapter = frame_evaluate_test_adapter()?;
        let request_adapter = Arc::clone(&adapter);
        let request = std::thread::spawn(move || {
            request_adapter.handle_evaluate(
                1,
                1,
                Some(serde_json::json!({"expression": "$x", "frameId": 7})),
            )
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while adapter.debugger_query_count_for_test() == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        if adapter.debugger_query_count_for_test() == 0 {
            return Err("evaluate query was not submitted".into());
        }
        {
            let mut session = lock_or_recover(&adapter.session, "test.session");
            session.as_mut().ok_or("missing test session")?.stopped_generation = 1;
        }
        adapter.push_recent_output_line_for_test("DAP_BEGIN_1");
        adapter.push_recent_output_line_for_test("$x = 42");
        adapter.push_recent_output_line_for_test("DAP_END_1");
        let response = request.join().map_err(|_| "evaluate thread panicked")?;
        match response {
            DapMessage::Response { success: false, message: Some(message), .. } => {
                if !message.contains("stale") {
                    return Err(format!("unexpected stale response: {message}").into());
                }
            }
            other => return Err(format!("expected stale evaluate rejection, got {other:?}").into()),
        }
        let session = lock_or_recover(&adapter.session, "test.session");
        let cache_count =
            session.as_ref().ok_or("missing test session")?.variable_cache.all_variables().count();
        if cache_count != 0 {
            return Err(
                format!("stale scalar evaluation populated {cache_count} cache entries").into()
            );
        }
        Ok(())
    }

    #[test]
    fn frame_evaluate_rejects_delayed_payload_after_running_transition()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::time::Duration;

        let adapter = frame_evaluate_test_adapter()?;

        let request_adapter = Arc::clone(&adapter);
        let request = std::thread::spawn(move || {
            request_adapter.handle_evaluate(
                1,
                1,
                Some(serde_json::json!({"expression": "%hash", "frameId": 7})),
            )
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while adapter.debugger_query_count_for_test() == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        if adapter.debugger_query_count_for_test() == 0 {
            return Err("evaluate query was not submitted".into());
        }
        {
            let mut session = lock_or_recover(&adapter.session, "test.session");
            session.as_mut().ok_or("missing test session")?.state = DebugState::Running;
        }
        adapter.push_recent_output_line_for_test("DAP_BEGIN_1");
        adapter.push_recent_output_line_for_test("%hash = {a => 1}");
        adapter.push_recent_output_line_for_test("DAP_END_1");
        let response = request.join().map_err(|_| "evaluate thread panicked")?;
        match response {
            DapMessage::Response { success: false, message: Some(message), .. } => {
                if !message.contains("stale") {
                    return Err(format!("unexpected stale response: {message}").into());
                }
            }
            other => return Err(format!("expected stale evaluate rejection, got {other:?}").into()),
        }
        let session = lock_or_recover(&adapter.session, "test.session");
        let cache_count =
            session.as_ref().ok_or("missing test session")?.variable_cache.all_variables().count();
        if cache_count != 0 {
            return Err(format!("running transition populated {cache_count} cache entries").into());
        }
        Ok(())
    }

    #[test]
    fn frame_evaluate_rejects_replacement_payload_then_recovers()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::super::session::{DebugSession, ResumeMode};
        use std::process::{Command, Stdio};
        use std::sync::Arc;
        use std::time::Duration;
        use std::{collections::HashMap, path::PathBuf};

        let adapter = frame_evaluate_test_adapter()?;
        let keepalive = || {
            Command::new("perl")
                .arg("-e")
                .arg("while (<STDIN>) {}")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
        };
        let old_ref = adapter.allocate_evaluate_result_ref("%old", "{old => 1}", "HASH", None);
        if old_ref == 0 {
            return Err("failed to seed prior replacement cache".into());
        }

        let request_adapter = Arc::clone(&adapter);
        let request = std::thread::spawn(move || {
            request_adapter.handle_evaluate(
                1,
                1,
                Some(serde_json::json!({"expression": "%hash", "frameId": 7})),
            )
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while adapter.debugger_query_count_for_test() == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        if adapter.debugger_query_count_for_test() == 0 {
            return Err("evaluate query was not submitted".into());
        }

        let replacement = keepalive()?;
        let old_child = {
            let mut session = lock_or_recover(&adapter.session, "test.session");
            let current = session.take().ok_or("missing test session")?;
            *session = Some(DebugSession {
                process: replacement,
                state: DebugState::Stopped,
                stack_frames: vec![crate::types::StackFrame::new(
                    7,
                    "main::test",
                    crate::types::Source::new("fixture.pl"),
                    1,
                )],
                stack_frame_arguments: HashMap::new(),
                variable_cache: Default::default(),
                thread_id: 1,
                debuggee_cwd: PathBuf::from("."),
                last_resume_mode: ResumeMode::Unknown,
                reader_stop_epoch: 0,
                initial_stop_pending: false,
                entry_stop_pending: false,
                stopped_generation: 0,
                module_generation: crate::reload::RuntimeModuleGenerationClock::new(),
            });
            current.process
        };
        let mut old_child = old_child;
        let _ = old_child.kill();
        let _ = old_child.wait();
        adapter.begin_session_generation_with_reason("test_replacement");
        adapter.operation_broker.open_session();
        adapter.push_recent_output_line_for_test("DAP_BEGIN_2");
        adapter.push_recent_output_line_for_test("%hash = {a => 1}");
        adapter.push_recent_output_line_for_test("DAP_END_2");
        let response = request.join().map_err(|_| "evaluate thread panicked")?;
        match response {
            DapMessage::Response { success: false, message: Some(message), .. } => {
                if !(message.contains("stale") || message.contains("session")) {
                    return Err(format!("unexpected replacement response: {message}").into());
                }
            }
            other => return Err(format!("expected replacement rejection, got {other:?}").into()),
        }
        let session = lock_or_recover(&adapter.session, "test.session");
        let replacement_cache_count =
            session.as_ref().ok_or("missing test session")?.variable_cache.all_variables().count();
        if replacement_cache_count != 0 {
            return Err(format!(
                "replacement payload populated {replacement_cache_count} cache entries"
            )
            .into());
        }
        drop(session);

        let request_adapter = Arc::clone(&adapter);
        let request = std::thread::spawn(move || {
            request_adapter.handle_evaluate(
                2,
                2,
                Some(serde_json::json!({"expression": "%hash", "frameId": 7})),
            )
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while adapter.debugger_query_count_for_test() < 2 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        if adapter.debugger_query_count_for_test() < 2 {
            return Err("replacement evaluate query was not submitted".into());
        }
        adapter.push_recent_output_line_for_test("DAP_BEGIN_3");
        adapter.push_recent_output_line_for_test("%hash = {a => 1}");
        adapter.push_recent_output_line_for_test("DAP_END_3");
        let response = request.join().map_err(|_| "replacement thread panicked")?;
        match response {
            DapMessage::Response { success: true, .. } => {}
            other => {
                return Err(format!("expected fresh replacement success, got {other:?}").into());
            }
        }
        let session = lock_or_recover(&adapter.session, "test.session");
        let fresh_cache_count =
            session.as_ref().ok_or("missing test session")?.variable_cache.all_variables().count();
        if fresh_cache_count != 1 {
            return Err(format!(
                "fresh replacement payload populated {fresh_cache_count} cache entries"
            )
            .into());
        }
        Ok(())
    }

    #[test]
    fn frame_evaluate_accepts_current_delayed_payload() -> Result<(), Box<dyn std::error::Error>> {
        use std::time::Duration;

        let adapter = frame_evaluate_test_adapter()?;

        let request_adapter = Arc::clone(&adapter);
        let request = std::thread::spawn(move || {
            request_adapter.handle_evaluate(
                1,
                1,
                Some(serde_json::json!({"expression": "%hash", "frameId": 7})),
            )
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while adapter.debugger_query_count_for_test() == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        if adapter.debugger_query_count_for_test() == 0 {
            return Err("evaluate query was not submitted".into());
        }
        adapter.push_recent_output_line_for_test("DAP_BEGIN_1");
        adapter.push_recent_output_line_for_test("%hash = {a => 1}");
        adapter.push_recent_output_line_for_test("DAP_END_1");
        let response = request.join().map_err(|_| "evaluate thread panicked")?;
        match response {
            DapMessage::Response { success: true, .. } => {
                let session = lock_or_recover(&adapter.session, "test.session");
                let cache_count = session
                    .as_ref()
                    .ok_or("missing test session")?
                    .variable_cache
                    .all_variables()
                    .count();
                if cache_count == 0 {
                    return Err("current expandable evaluation did not populate its cache".into());
                }
                Ok(())
            }
            other => Err(format!("expected current evaluate success, got {other:?}").into()),
        }
    }

    #[test]
    fn allocate_returns_zero_for_non_expandable_type() {
        // Covers the early-return `if !Self::result_type_is_expandable` arm.
        let adapter = DebugAdapter::new();
        let ref_val = adapter.allocate_evaluate_result_ref("$x", "42", "SCALAR", None);
        assert_eq!(
            ref_val, 0,
            "allocate_evaluate_result_ref must return 0 for non-expandable scalar type"
        );
    }

    #[test]
    fn allocate_returns_zero_for_ref_type_no_session() {
        // Cover REF type (not just HASH/ARRAY) through the no-session path.
        let adapter = DebugAdapter::new();
        let ref_val = adapter.allocate_evaluate_result_ref("\\$x", "REF(0xabcd)", "REF", None);
        assert_eq!(ref_val, 0, "REF type with no session must return 0");
    }

    #[test]
    fn allocate_returns_zero_for_blessed_hash_no_session() {
        // Cover the contains-HASH arm of result_type_is_expandable through the
        // no-session path of allocate_evaluate_result_ref.
        let adapter = DebugAdapter::new();
        let ref_val = adapter.allocate_evaluate_result_ref(
            "$obj",
            "SomeClass=HASH(0x1)",
            "SomeClass=HASH",
            None,
        );
        assert_eq!(ref_val, 0, "blessed HASH type with no session must return 0");
    }

    #[test]
    fn allocate_returns_zero_for_blessed_array_no_session() {
        // Cover the contains-ARRAY arm of result_type_is_expandable through the
        // no-session path of allocate_evaluate_result_ref.
        let adapter = DebugAdapter::new();
        let ref_val =
            adapter.allocate_evaluate_result_ref("$arr_obj", "Iter=ARRAY(0x1)", "Iter=ARRAY", None);
        assert_eq!(ref_val, 0, "blessed ARRAY type with no session must return 0");
    }

    // -----------------------------------------------------------------------
    // allocate_evaluate_result_ref — session-present path (lines 511-530).
    // When a live session is present and the type is expandable, allocate a
    // non-zero variablesReference in the 1_000_000+ range and cache the entry.
    // -----------------------------------------------------------------------

    #[test]
    fn allocate_returns_nonzero_with_live_session_and_hash_type()
    -> Result<(), Box<dyn std::error::Error>> {
        // Covers the session-present branch: raw_counter fetch_add, eval_ref
        // computation (1_000_000 base), Variable construction, cache upsert.
        let adapter = DebugAdapter::new();
        adapter.seed_session_for_test()?;

        let ref_val = adapter.allocate_evaluate_result_ref("$h", "HASH(0x1234)", "HASH", None);

        assert!(
            ref_val >= 1_000_000,
            "variablesReference must be in the 1_000_000+ range to avoid scope-ref collision; got {ref_val}"
        );
        assert_ne!(ref_val, 0, "session-present HASH must return non-zero variablesReference");
        Ok(())
    }

    #[test]
    fn allocate_returns_nonzero_with_live_session_and_array_type()
    -> Result<(), Box<dyn std::error::Error>> {
        // Same session-present coverage path for ARRAY type.
        let adapter = DebugAdapter::new();
        adapter.seed_session_for_test()?;

        let ref_val = adapter.allocate_evaluate_result_ref("@arr", "ARRAY(0xabcd)", "ARRAY", None);

        assert!(ref_val >= 1_000_000, "ARRAY ref must be in 1_000_000+ range; got {ref_val}");
        assert_ne!(ref_val, 0, "session-present ARRAY must return non-zero variablesReference");
        Ok(())
    }

    #[test]
    fn allocate_refs_are_monotonically_increasing() -> Result<(), Box<dyn std::error::Error>> {
        // Verifies successive allocations increment the counter so refs are
        // unique — covers the fetch_add path through multiple calls.
        let adapter = DebugAdapter::new();
        adapter.seed_session_for_test()?;

        let ref1 = adapter.allocate_evaluate_result_ref("$a", "HASH(0x1)", "HASH", None);
        let ref2 = adapter.allocate_evaluate_result_ref("$b", "HASH(0x2)", "HASH", None);

        assert!(ref1 >= 1_000_000, "first ref must be in 1_000_000+ range; got {ref1}");
        assert!(ref2 > ref1, "second ref must be greater than first; got ref1={ref1}, ref2={ref2}");
        Ok(())
    }

    #[test]
    fn allocate_caches_placeholder_variable_in_session() -> Result<(), Box<dyn std::error::Error>> {
        // Verifies the allocated ref is retrievable from the session cache via
        // get_page — proving the upsert call ran and the placeholder was stored.
        let adapter = DebugAdapter::new();
        adapter.seed_session_for_test()?;

        let expression = "$my_hash";
        let result_val = "HASH(0x5678)";
        let result_type = "HASH";
        let ref_val =
            adapter.allocate_evaluate_result_ref(expression, result_val, result_type, None);

        assert!(ref_val >= 1_000_000, "ref must be in 1_000_000+ range; got {ref_val}");
        let ref_i32 = ref_val as i32;

        // Read the placeholder back from the session variable_cache.
        let mut session_guard =
            lock_or_recover(&adapter.session, "test_allocate_caches_placeholder");
        let vars = session_guard.as_mut().and_then(|s| s.variable_cache.get_page(ref_i32, 0, 10));
        assert!(vars.is_some(), "cache must contain the placeholder variable for ref {ref_val}");
        let vars = vars.unwrap_or_default();
        assert_eq!(vars.len(), 1, "exactly one placeholder variable expected; got {}", vars.len());
        assert_eq!(vars[0].row.name, expression, "placeholder name must match expression");
        assert_eq!(vars[0].row.value, result_val, "placeholder value must match result");
        Ok(())
    }
}
