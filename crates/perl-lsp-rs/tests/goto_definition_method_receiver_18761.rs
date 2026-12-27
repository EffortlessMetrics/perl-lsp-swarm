//! Regression tests for #18761: method definition and hover at call sites.
//!
//! Four navigation shapes from the issue's probe, each pinned at the LSP
//! surface:
//!
//! 1. a typed accessor chain (`$self->order->total_cents`, `has order` with
//!    `isa => 'Store::Order'`) resolves cross-file to the accessor's class —
//!    even though the caller's own package declares a same-named sub
//!    (Receipt.pm:21 shape);
//! 2. the same chain without `isa` refuses honestly (`[]`) instead of
//!    answering the enclosing same-named sub, and a sub-param receiver
//!    (`my ($self, $product) = @_; $product->in_stock`) refuses too instead of
//!    attributing the method to the caller's package;
//! 3. a cursor on the `->` arrow bytes of an unresolvable call refuses — the
//!    arrow names the call, so the enclosing-sub leak (#18110) must not ship;
//! 4. heredoc bodies gate through the source-region index (definition null,
//!    like hover already was), while the identical call in real code resolves.
//!
//! Plus the hover slice: a constructor-bound receiver (`my $inv =
//! Inventory->new`) now reaches the inherited-method card path, while an
//! untyped receiver's hover stays the generic token card (slice boundary
//! against #9047's richer untyped cards).

mod support;

use std::time::Duration;

use serde_json::{Value, json};
use support::lsp_harness::{LspHarness, TempWorkspace};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const ORDER_PM: &str = r#"package Store::Order;
use Moo;

has items => (is => 'ro', isa => 'ArrayRef');

sub total_cents {
    my ($self) = @_;
    return 4210;
}

sub add_item {
    my ($self, $product) = @_;
    return $product->in_stock;
}

sub patrol {
    my ($self) = @_;
    return $self->patrol('again');
}

1;
"#;

const RECEIPT_PM_TYPED: &str = r#"package Store::Receipt;
use Moo;

has order => (is => 'ro', isa => 'Store::Order');

sub total_cents {
    my ($self) = @_;
    return $self->order->total_cents;
}

sub render {
    my ($self) = @_;
    my $text = <<"END_RECEIPT";
Total: format_money($self->total_cents)
END_RECEIPT
    return $self->total_cents . $text;
}

1;
"#;

const RECEIPT_PM_UNTYPED: &str = r#"package Store::Receipt;
use Moo;

has order => (is => 'ro');

sub total_cents {
    my ($self) = @_;
    return $self->order->total_cents;
}

1;
"#;

const INVENTORY_PM: &str = r#"package Store::Inventory;

sub new {
    my ($class) = @_;
    return bless {}, $class;
}

sub in_stock {
    my ($self) = @_;
    return 1;
}

sub lookup {
    my ($self) = @_;
    return $self->in_stock;
}

1;
"#;

const HOVER_INVENTORY_PM: &str = r#"package Inventory;

sub new {
    my ($class) = @_;
    return bless {}, $class;
}

sub restock {
    my ($self, $count) = @_;
    return $count;
}

1;
"#;

/// The constructor-bound call lives in a different package and file from the
/// class, so no same-file `sub restock` can answer the hover on its own.
const HOVER_SHOP_PM: &str = r#"package Shop;
use Inventory;

sub check {
    my ($self) = @_;
    my $inv = Inventory->new;
    return $inv->restock(5);
}

1;
"#;

/// A sub-param receiver whose caller package declares a same-named decoy
/// `sub in_stock`: the old current-package fallback answered exactly that sub.
const ORDER_PM_LOCAL_IN_STOCK: &str = r#"package Store::Order;

sub in_stock {
    my ($self) = @_;
    return 0;
}

sub add_item {
    my ($self, $product) = @_;
    return $product->in_stock;
}

1;
"#;

fn pos_of(source: &str, needle: &str, occurrence: usize) -> Result<(u32, u32), String> {
    let mut seen = 0;
    for (line_idx, line) in source.lines().enumerate() {
        let mut from = 0;
        while let Some(idx) = line[from..].find(needle) {
            let abs = from + idx;
            if seen == occurrence {
                return Ok((line_idx as u32, abs as u32));
            }
            seen += 1;
            from = abs + 1;
        }
    }
    Err(format!("needle {needle:?} occurrence {occurrence} not found in:\n{source}"))
}

fn describe(result: &Value) -> String {
    match result {
        Value::Null => "null".to_string(),
        Value::Array(items) if items.is_empty() => "[]".to_string(),
        Value::Array(items) => items
            .iter()
            .map(|item| {
                let uri = item.get("uri").and_then(Value::as_str).unwrap_or("<?>");
                let point = |side: &str| {
                    item.pointer(&format!("/range/{side}"))
                        .map(|p| {
                            format!(
                                "{}:{}",
                                p.get("line").and_then(Value::as_u64).unwrap_or(99_999),
                                p.get("character").and_then(Value::as_u64).unwrap_or(99_999)
                            )
                        })
                        .unwrap_or_else(|| "?".into())
                };
                format!("{uri} @{}-{}", point("start"), point("end"))
            })
            .collect::<Vec<_>>()
            .join("; "),
        other => format!("{other}"),
    }
}

fn assert_refusal(result: &Value, label: &str) {
    let clean = result.is_null() || result.as_array().is_some_and(|items| items.is_empty());
    assert!(clean, "{label} must refuse without a target, got: {}", describe(result));
}

fn goto_def(
    harness: &mut LspHarness,
    uri: &str,
    line: u32,
    character: u32,
) -> Result<Value, Box<dyn std::error::Error>> {
    Ok(harness.request_with_timeout(
        "textDocument/definition",
        json!({
            "textDocument": {"uri": uri},
            "position": {"line": line, "character": character}
        }),
        Duration::from_secs(3),
    )?)
}

fn hover_at(
    harness: &mut LspHarness,
    uri: &str,
    line: u32,
    character: u32,
) -> Result<Value, Box<dyn std::error::Error>> {
    Ok(harness.request_with_timeout(
        "textDocument/hover",
        json!({
            "textDocument": {"uri": uri},
            "position": {"line": line, "character": character}
        }),
        Duration::from_secs(3),
    )?)
}

fn hover_markdown(result: &Value) -> String {
    result
        .get("contents")
        .and_then(|contents| contents.get("value"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_default()
}

fn wait_ready(
    harness: &mut LspHarness,
    workspace: &TempWorkspace,
    symbol: &str,
    relative: &str,
) -> TestResult {
    harness.wait_for_symbol(symbol, Some(&workspace.uri(relative)), Duration::from_secs(5))?;
    Ok(())
}

fn open_files(
    harness: &mut LspHarness,
    workspace: &TempWorkspace,
    files: &[(&str, &str)],
) -> TestResult {
    for (relative, source) in files {
        harness.open(&workspace.uri(relative), source)?;
    }
    harness.barrier();
    Ok(())
}

/// Shape 1 + Receipt.pm:21: the typed chain resolves to `Store::Order`'s
/// `total_cents`, not to the enclosing same-named `Store::Receipt::total_cents`.
#[test]
fn typed_chain_resolves_cross_file_to_accessor_isa_class() -> TestResult {
    let workspace = TempWorkspace::new()?;
    workspace.write("lib/Store/Order.pm", ORDER_PM)?;
    workspace.write("lib/Store/Receipt.pm", RECEIPT_PM_TYPED)?;

    let mut harness = LspHarness::new();
    harness.initialize_with_root(&workspace.root_uri, None)?;
    open_files(
        &mut harness,
        &workspace,
        &[("lib/Store/Order.pm", ORDER_PM), ("lib/Store/Receipt.pm", RECEIPT_PM_TYPED)],
    )?;
    wait_ready(&mut harness, &workspace, "total_cents", "lib/Store/Order.pm")?;

    let receipt_uri = workspace.uri("lib/Store/Receipt.pm");
    // The chain selector inside `Store::Receipt::total_cents`.
    let (line, character) = pos_of(RECEIPT_PM_TYPED, "->total_cents", 0)?;
    let result = goto_def(&mut harness, &receipt_uri, line, character + 2)?;

    let locations = result.as_array().ok_or_else(|| {
        format!("expected a location array for the typed chain, got: {}", describe(&result))
    })?;
    assert!(
        !locations.is_empty(),
        "a typed accessor chain must resolve cross-file, got: {}",
        describe(&result)
    );
    let first = locations.first().ok_or("non-empty locations")?;
    let target_uri = first.get("uri").and_then(Value::as_str).ok_or("location uri")?;
    assert!(
        target_uri.ends_with("Store/Order.pm"),
        "typed chain must land in Order.pm, got: {}",
        describe(&result)
    );
    Ok(())
}

/// Shape 2a: without `isa`, the same chain refuses — never the enclosing
/// same-named `sub total_cents` (the old current-package fallback target).
#[test]
fn untyped_chain_refuses_instead_of_same_named_enclosing_sub() -> TestResult {
    let workspace = TempWorkspace::new()?;
    workspace.write("lib/Store/Order.pm", ORDER_PM)?;
    workspace.write("lib/Store/Receipt.pm", RECEIPT_PM_UNTYPED)?;

    let mut harness = LspHarness::new();
    harness.initialize_with_root(&workspace.root_uri, None)?;
    open_files(
        &mut harness,
        &workspace,
        &[("lib/Store/Order.pm", ORDER_PM), ("lib/Store/Receipt.pm", RECEIPT_PM_UNTYPED)],
    )?;
    wait_ready(&mut harness, &workspace, "total_cents", "lib/Store/Order.pm")?;

    let receipt_uri = workspace.uri("lib/Store/Receipt.pm");
    let (line, character) = pos_of(RECEIPT_PM_UNTYPED, "->total_cents", 0)?;
    let result = goto_def(&mut harness, &receipt_uri, line, character + 2)?;
    assert_refusal(
        &result,
        "an untyped chain (has order without isa) must not answer the local same-named sub",
    );
    Ok(())
}

/// Shape 2b: a sub-param receiver (`$product` from `@_`) refuses on the token —
/// and on the arrow bytes too, where the #18110 regex found nothing (#18761
/// step 3: the arrow names the call).
#[test]
fn sub_param_receiver_refuses_on_token_and_on_arrow() -> TestResult {
    let workspace = TempWorkspace::new()?;
    workspace.write("lib/Store/Order.pm", ORDER_PM_LOCAL_IN_STOCK)?;
    workspace.write("lib/Store/Inventory.pm", INVENTORY_PM)?;

    let mut harness = LspHarness::new();
    harness.initialize_with_root(&workspace.root_uri, None)?;
    open_files(
        &mut harness,
        &workspace,
        &[
            ("lib/Store/Order.pm", ORDER_PM_LOCAL_IN_STOCK),
            ("lib/Store/Inventory.pm", INVENTORY_PM),
        ],
    )?;
    wait_ready(&mut harness, &workspace, "in_stock", "lib/Store/Inventory.pm")?;

    let order_uri = workspace.uri("lib/Store/Order.pm");
    let (line, character) = pos_of(ORDER_PM_LOCAL_IN_STOCK, "return $product->in_stock", 0)?;

    let on_token =
        goto_def(&mut harness, &order_uri, line, character + "return $product->".len() as u32)?;
    assert_refusal(
        &on_token,
        "a sub-param receiver must refuse rather than answer the caller package's same-named `sub in_stock`",
    );

    // The `>` of the arrow: `return $product->in_stock` — the arrow starts
    // after `return $product`.
    let on_arrow =
        goto_def(&mut harness, &order_uri, line, character + "return $product".len() as u32 + 1)?;
    assert_refusal(
        &on_arrow,
        "the arrow bytes of an unresolvable call must refuse without the enclosing sub",
    );
    Ok(())
}

/// The caret at the end of an untyped receiver (`$product|->in_stock`), where
/// editors put it at the end of the word, still answers the variable's own
/// declaration: refusing the unknown method must not refuse the receiver.
#[test]
fn caret_at_end_of_untyped_receiver_resolves_the_variable() -> TestResult {
    const SIGNATURE_PM: &str = r#"package Store::Shelf;
use v5.36;

sub in_stock {
    return 0;
}

sub stock_item ($self, $product) {
    return $product->in_stock;
}

1;
"#;

    let workspace = TempWorkspace::new()?;
    workspace.write("lib/Store/Order.pm", ORDER_PM_LOCAL_IN_STOCK)?;
    workspace.write("lib/Store/Shelf.pm", SIGNATURE_PM)?;

    let mut harness = LspHarness::new();
    harness.initialize_with_root(&workspace.root_uri, None)?;
    open_files(
        &mut harness,
        &workspace,
        &[("lib/Store/Order.pm", ORDER_PM_LOCAL_IN_STOCK), ("lib/Store/Shelf.pm", SIGNATURE_PM)],
    )?;
    wait_ready(&mut harness, &workspace, "add_item", "lib/Store/Order.pm")?;
    wait_ready(&mut harness, &workspace, "stock_item", "lib/Store/Shelf.pm")?;

    for (relative, source) in
        [("lib/Store/Order.pm", ORDER_PM_LOCAL_IN_STOCK), ("lib/Store/Shelf.pm", SIGNATURE_PM)]
    {
        let uri = workspace.uri(relative);
        // The first `$product` is the declaration, in `my (...)` or the signature.
        let (decl_line, decl_character) = pos_of(source, "$product", 0)?;
        let (line, character) = pos_of(source, "$product->in_stock", 0)?;
        let result = goto_def(&mut harness, &uri, line, character + "$product".len() as u32)?;

        let first = result.as_array().and_then(|items| items.first()).ok_or_else(|| {
            format!("{relative}: expected `$product`'s declaration, got: {}", describe(&result))
        })?;
        let target_uri = first.get("uri").and_then(Value::as_str).ok_or("location uri")?;
        assert!(target_uri.ends_with(relative), "{relative}: got: {}", describe(&result));
        assert_eq!(
            first.pointer("/range/start"),
            Some(&json!({"line": decl_line, "character": decl_character})),
            "{relative}: must land on `$product`'s declaration, got: {}",
            describe(&result)
        );
    }
    Ok(())
}

/// Control for the same-name exemption: plain `$self->patrol` recursion still
/// navigates to its own declaration — the refusal must stay chain-scoped.
#[test]
fn same_name_recursion_with_variable_receiver_still_navigates() -> TestResult {
    let workspace = TempWorkspace::new()?;
    workspace.write("lib/Store/Order.pm", ORDER_PM)?;

    let mut harness = LspHarness::new();
    harness.initialize_with_root(&workspace.root_uri, None)?;
    open_files(&mut harness, &workspace, &[("lib/Store/Order.pm", ORDER_PM)])?;
    wait_ready(&mut harness, &workspace, "patrol", "lib/Store/Order.pm")?;

    let order_uri = workspace.uri("lib/Store/Order.pm");
    let (line, character) = pos_of(ORDER_PM, "$self->patrol", 0)?;
    let result = goto_def(&mut harness, &order_uri, line, character + "$self->".len() as u32)?;

    let locations = result.as_array().ok_or_else(|| {
        format!("expected a location array for plain recursion, got: {}", describe(&result))
    })?;
    assert!(
        !locations.is_empty(),
        "same-name recursion for a plain variable receiver must keep navigating, got: {}",
        describe(&result)
    );
    let first = locations.first().ok_or("non-empty locations")?;
    let start_line = first.pointer("/range/start/line").and_then(Value::as_u64).ok_or("range")?;
    let patrol_decl_line = ORDER_PM
        .lines()
        .position(|l| l.trim().starts_with("sub patrol"))
        .ok_or("patrol decl line")? as u64;
    assert_eq!(
        start_line,
        patrol_decl_line,
        "recursion must land on `sub patrol` itself, got: {}",
        describe(&result)
    );
    Ok(())
}

/// Shape 3 (issue defect 5): the heredoc body gates through the source-region
/// index — definition is null there, hover stays null, and the identical call
/// in real code still resolves.
#[test]
fn heredoc_cursor_refuses_while_same_call_in_code_resolves() -> TestResult {
    let workspace = TempWorkspace::new()?;
    workspace.write("lib/Store/Order.pm", ORDER_PM)?;
    workspace.write("lib/Store/Receipt.pm", RECEIPT_PM_TYPED)?;

    let mut harness = LspHarness::new();
    harness.initialize_with_root(&workspace.root_uri, None)?;
    open_files(
        &mut harness,
        &workspace,
        &[("lib/Store/Order.pm", ORDER_PM), ("lib/Store/Receipt.pm", RECEIPT_PM_TYPED)],
    )?;
    wait_ready(&mut harness, &workspace, "total_cents", "lib/Store/Order.pm")?;

    let receipt_uri = workspace.uri("lib/Store/Receipt.pm");
    // In-heredoc call text: `format_money($self->total_cents)` on the heredoc
    // line. Definition must refuse (null) and hover must refuse too.
    let heredoc_line = RECEIPT_PM_TYPED
        .lines()
        .position(|l| l.starts_with("Total: format_money("))
        .ok_or("heredoc content line not found")? as u32;
    let heredoc_col = RECEIPT_PM_TYPED
        .lines()
        .nth(heredoc_line as usize)
        .and_then(|l| l.find("$self->total_cents"))
        .ok_or("heredoc call not found")? as u32
        + "$self->".len() as u32;

    let def_in_heredoc = goto_def(&mut harness, &receipt_uri, heredoc_line, heredoc_col)?;
    assert!(
        def_in_heredoc.is_null(),
        "definition inside a heredoc body must be null, got: {}",
        describe(&def_in_heredoc)
    );
    let hover_in_heredoc = hover_at(&mut harness, &receipt_uri, heredoc_line, heredoc_col)?;
    assert!(
        hover_in_heredoc.is_null(),
        "hover inside a heredoc body must stay null, got: {}",
        describe(&hover_in_heredoc)
    );

    // Control: the identical selector in real code resolves to the local sub.
    let code_line = RECEIPT_PM_TYPED
        .lines()
        .position(|l| l.contains("return $self->total_cents . $text;"))
        .ok_or("real-code call line not found")? as u32;
    let code_col = RECEIPT_PM_TYPED
        .lines()
        .nth(code_line as usize)
        .and_then(|l| l.find("$self->total_cents"))
        .ok_or("real-code call not found")? as u32
        + "$self->".len() as u32;
    let def_in_code = goto_def(&mut harness, &receipt_uri, code_line, code_col)?;
    let locations = def_in_code.as_array().ok_or_else(|| {
        format!("expected locations for the real-code call, got: {}", describe(&def_in_code))
    })?;
    assert!(
        !locations.is_empty(),
        "the identical call in real code must still resolve, got: {}",
        describe(&def_in_code)
    );
    Ok(())
}

/// Hover slice: a constructor-bound receiver reaches the inherited-method card
/// path; an untyped receiver stays on the generic token card (slice boundary
/// against #9047).
#[test]
fn hover_on_constructor_bound_receiver_shows_signature_card() -> TestResult {
    let workspace = TempWorkspace::new()?;
    workspace.write("lib/Inventory.pm", HOVER_INVENTORY_PM)?;
    workspace.write("lib/Shop.pm", HOVER_SHOP_PM)?;

    let mut harness = LspHarness::new();
    harness.initialize_with_root(&workspace.root_uri, None)?;
    open_files(
        &mut harness,
        &workspace,
        &[("lib/Inventory.pm", HOVER_INVENTORY_PM), ("lib/Shop.pm", HOVER_SHOP_PM)],
    )?;
    wait_ready(&mut harness, &workspace, "restock", "lib/Inventory.pm")?;

    let shop_uri = workspace.uri("lib/Shop.pm");
    let (line, character) = pos_of(HOVER_SHOP_PM, "$inv->restock", 0)?;
    let on_method = hover_at(&mut harness, &shop_uri, line, character + "$inv->".len() as u32)?;
    let typed_markdown = hover_markdown(&on_method);
    assert!(
        typed_markdown.contains("Inventory::restock"),
        "a constructor-bound receiver must reach Inventory's method card, got: {typed_markdown:?}"
    );

    // Slice boundary: an untyped sub-param receiver (`$product->in_stock`)
    // keeps exactly the generic token card even though Store::Inventory
    // declares `in_stock` — richer untyped cards are #9047.
    let workspace2 = TempWorkspace::new()?;
    workspace2.write("lib/Store/Order.pm", ORDER_PM)?;
    workspace2.write("lib/Store/Inventory.pm", INVENTORY_PM)?;
    let mut harness2 = LspHarness::new();
    harness2.initialize_with_root(&workspace2.root_uri, None)?;
    open_files(
        &mut harness2,
        &workspace2,
        &[("lib/Store/Order.pm", ORDER_PM), ("lib/Store/Inventory.pm", INVENTORY_PM)],
    )?;
    wait_ready(&mut harness2, &workspace2, "in_stock", "lib/Store/Inventory.pm")?;

    let order_uri = workspace2.uri("lib/Store/Order.pm");
    let (line2, character2) = pos_of(ORDER_PM, "$product->in_stock", 0)?;
    let untyped =
        hover_at(&mut harness2, &order_uri, line2, character2 + "$product->".len() as u32)?;
    assert_eq!(
        hover_markdown(&untyped).trim(),
        "**Perl**: `in_stock`",
        "an untyped receiver must keep the generic token card"
    );
    Ok(())
}

const SAME_FILE_TYPED_CHAIN_PM: &str = r#"package Store::Order;
use Moo;

sub total_cents {
    my ($self) = @_;
    return 4210;
}

package Store::Receipt;
use Moo;

has order => (is => 'ro', isa => 'Store::Order');

sub render {
    my ($self) = @_;
    return $self->order->total_cents;
}

1;
"#;

const UPPERCASE_ORDER_PM: &str = r#"package Order;

sub new {
    my ($class) = @_;
    return bless {}, $class;
}

sub total_cents {
    my ($self) = @_;
    return 4210;
}

1;
"#;

const UPPERCASE_ACCESSOR_CHAIN_PM: &str = r#"package Store::Receipt;
use Moo;

has Order => (is => 'ro');

sub render {
    my ($self) = @_;
    return $self->Order->total_cents;
}

1;
"#;

/// Review follow-up: a typed chain whose `isa` class is declared in the same
/// file keeps its same-file answer — the chain refusal applies only when the
/// receiver is unknown or names a different package than the target.
#[test]
fn same_file_typed_chain_keeps_matching_package_answer() -> TestResult {
    let workspace = TempWorkspace::new()?;
    workspace.write("lib/Store/Receipt.pm", SAME_FILE_TYPED_CHAIN_PM)?;

    let mut harness = LspHarness::new();
    harness.initialize_with_root(&workspace.root_uri, None)?;
    open_files(&mut harness, &workspace, &[("lib/Store/Receipt.pm", SAME_FILE_TYPED_CHAIN_PM)])?;
    wait_ready(&mut harness, &workspace, "total_cents", "lib/Store/Receipt.pm")?;

    let receipt_uri = workspace.uri("lib/Store/Receipt.pm");
    let (line, character) = pos_of(SAME_FILE_TYPED_CHAIN_PM, "->total_cents", 0)?;
    let result = goto_def(&mut harness, &receipt_uri, line, character + 2)?;
    let (decl_line, _) = pos_of(SAME_FILE_TYPED_CHAIN_PM, "sub total_cents", 0)?;

    let locations = result.as_array().ok_or_else(|| {
        format!(
            "expected a location array for the same-file typed chain, got: {}",
            describe(&result)
        )
    })?;
    let first = locations.first().ok_or_else(|| {
        format!("a same-file typed chain must resolve, got: {}", describe(&result))
    })?;
    let target_line = first.pointer("/range/start/line").and_then(Value::as_u64);
    assert_eq!(
        target_line,
        Some(u64::from(decl_line)),
        "same-file typed chain must land on Store::Order::total_cents, got: {}",
        describe(&result)
    );
    Ok(())
}

/// Review follow-up: an untyped chain whose accessor name is package-shaped
/// (`$self->Order->total_cents`) must not hover as `Order::total_cents` — the
/// text fallback would read the previous method name as the receiver.
#[test]
fn hover_on_untyped_chain_does_not_borrow_accessor_name_as_package() -> TestResult {
    let workspace = TempWorkspace::new()?;
    workspace.write("lib/Order.pm", UPPERCASE_ORDER_PM)?;
    workspace.write("lib/Store/Receipt.pm", UPPERCASE_ACCESSOR_CHAIN_PM)?;

    let mut harness = LspHarness::new();
    harness.initialize_with_root(&workspace.root_uri, None)?;
    open_files(
        &mut harness,
        &workspace,
        &[
            ("lib/Order.pm", UPPERCASE_ORDER_PM),
            ("lib/Store/Receipt.pm", UPPERCASE_ACCESSOR_CHAIN_PM),
        ],
    )?;
    wait_ready(&mut harness, &workspace, "total_cents", "lib/Order.pm")?;

    let receipt_uri = workspace.uri("lib/Store/Receipt.pm");
    let (line, character) = pos_of(UPPERCASE_ACCESSOR_CHAIN_PM, "->total_cents", 0)?;
    let result = hover_at(&mut harness, &receipt_uri, line, character + 2)?;
    let markdown = hover_markdown(&result);
    assert!(
        !markdown.contains("Order::total_cents") && !markdown.contains("sub total_cents"),
        "an untyped chain must not attribute the method to the accessor's name, got: {markdown:?}"
    );
    Ok(())
}

const WIDGET_PM: &str = r#"package W;

sub frob {
    my ($self) = @_;
    return 1;
}

1;
"#;

const WIDGET_CALLER_PM: &str = r#"package Caller;

sub poke {
    my ($self, $w) = @_;
    return $w->frob;
}

1;
"#;

/// Scope boundary: definition refuses an unresolved receiver, but Find
/// References stays name-keyed — the cross-file `sub frob` declaration is
/// still reported for an untyped `$w->frob` call.
#[test]
fn references_on_untyped_receiver_still_include_cross_file_declaration() -> TestResult {
    let workspace = TempWorkspace::new()?;
    workspace.write("lib/W.pm", WIDGET_PM)?;
    workspace.write("lib/Caller.pm", WIDGET_CALLER_PM)?;

    let mut harness = LspHarness::new();
    harness.initialize_with_root(&workspace.root_uri, None)?;
    open_files(
        &mut harness,
        &workspace,
        &[("lib/W.pm", WIDGET_PM), ("lib/Caller.pm", WIDGET_CALLER_PM)],
    )?;
    wait_ready(&mut harness, &workspace, "frob", "lib/W.pm")?;

    let caller_uri = workspace.uri("lib/Caller.pm");
    let (line, character) = pos_of(WIDGET_CALLER_PM, "$w->frob", 0)?;
    let cursor = character + "$w->".len() as u32;

    let definition = goto_def(&mut harness, &caller_uri, line, cursor)?;
    assert_refusal(&definition, "definition on an untyped receiver");

    let references = harness.request_with_timeout(
        "textDocument/references",
        json!({
            "textDocument": {"uri": caller_uri},
            "position": {"line": line, "character": cursor},
            "context": {"includeDeclaration": true}
        }),
        Duration::from_secs(3),
    )?;
    let (decl_line, _) = pos_of(WIDGET_PM, "sub frob", 0)?;
    let has_declaration = references.as_array().is_some_and(|items| {
        items.iter().any(|item| {
            item.get("uri").and_then(Value::as_str).is_some_and(|uri| uri.ends_with("lib/W.pm"))
                && item.pointer("/range/start/line").and_then(Value::as_u64)
                    == Some(u64::from(decl_line))
        })
    });
    assert!(
        has_declaration,
        "references must still report W.pm's `sub frob`, got: {}",
        describe(&references)
    );
    Ok(())
}

const CONSTRUCTOR_CHAIN_PM: &str = r#"package Runner;

sub new {
    my ($class) = @_;
    return bless {}, $class;
}

sub run {
    my ($self) = @_;
    return 1;
}

sub main {
    return Runner->new->run;
}

sub again {
    return __PACKAGE__->new->run;
}

1;
"#;

/// A constructor chain (`Runner->new->run`, `__PACKAGE__->new->run`) resolves to the class: `new`
/// returns an instance of its receiver's class, so the receiver is known.
#[test]
fn constructor_chain_resolves_to_constructor_class() -> TestResult {
    let workspace = TempWorkspace::new()?;
    workspace.write("lib/Runner.pm", CONSTRUCTOR_CHAIN_PM)?;

    let mut harness = LspHarness::new();
    harness.initialize_with_root(&workspace.root_uri, None)?;
    open_files(&mut harness, &workspace, &[("lib/Runner.pm", CONSTRUCTOR_CHAIN_PM)])?;
    wait_ready(&mut harness, &workspace, "run", "lib/Runner.pm")?;

    let uri = workspace.uri("lib/Runner.pm");
    let (line, character) = pos_of(CONSTRUCTOR_CHAIN_PM, "->run", 0)?;
    let result = goto_def(&mut harness, &uri, line, character + 2)?;
    let (decl_line, _) = pos_of(CONSTRUCTOR_CHAIN_PM, "sub run", 0)?;
    let lands_on_run = result.as_array().is_some_and(|items| {
        items.iter().any(|item| {
            item.pointer("/range/start/line").and_then(Value::as_u64) == Some(u64::from(decl_line))
        })
    });
    assert!(lands_on_run, "Runner->new->run must land on `sub run`, got: {}", describe(&result));

    let (line, character) = pos_of(CONSTRUCTOR_CHAIN_PM, "->run", 1)?;
    let result = goto_def(&mut harness, &uri, line, character + 2)?;
    let lands_on_run = result.as_array().is_some_and(|items| {
        items.iter().any(|item| {
            item.pointer("/range/start/line").and_then(Value::as_u64) == Some(u64::from(decl_line))
        })
    });
    assert!(
        lands_on_run,
        "__PACKAGE__->new->run must land on `sub run`, got: {}",
        describe(&result)
    );
    Ok(())
}

const DIRECT_INVOCANT_PM: &str = r#"package Mini::DOM;
use strict;

sub ancestors { return $_[0]->_collect('ancestors'); }

sub following { return shift->_collect('following'); }

sub wrap {
    my $cb = sub { return $_[0]->_collect('cb'); };
    return $cb;
}

sub _collect {
    my ($self, $kind) = @_;
    return $kind;
}

1;
"#;

/// `$_[0]->m` and `shift->m` in a named sub read the invocant, the way Mojo::DOM
/// writes its helpers, and land on the package's own sub. Inside an anonymous
/// sub `$_[0]` is the closure's argument, so it stays an honest empty answer.
#[test]
fn direct_invocant_receivers_navigate_to_own_package() -> TestResult {
    let workspace = TempWorkspace::new()?;
    workspace.write("lib/Mini/DOM.pm", DIRECT_INVOCANT_PM)?;

    let mut harness = LspHarness::new();
    harness.initialize_with_root(&workspace.root_uri, None)?;
    open_files(&mut harness, &workspace, &[("lib/Mini/DOM.pm", DIRECT_INVOCANT_PM)])?;
    wait_ready(&mut harness, &workspace, "_collect", "lib/Mini/DOM.pm")?;

    let uri = workspace.uri("lib/Mini/DOM.pm");
    let (decl_line, _) = pos_of(DIRECT_INVOCANT_PM, "sub _collect", 0)?;
    for (occurrence, label) in [(0, "$_[0]->_collect"), (1, "shift->_collect")] {
        let (line, character) = pos_of(DIRECT_INVOCANT_PM, "->_collect", occurrence)?;
        let result = goto_def(&mut harness, &uri, line, character + 2)?;
        let lands = result.as_array().is_some_and(|items| {
            items.iter().any(|item| {
                item.pointer("/range/start/line").and_then(Value::as_u64)
                    == Some(u64::from(decl_line))
            })
        });
        assert!(lands, "{label} must land on `sub _collect`, got: {}", describe(&result));
    }

    let (line, character) = pos_of(DIRECT_INVOCANT_PM, "->_collect", 2)?;
    let result = goto_def(&mut harness, &uri, line, character + 2)?;
    assert_refusal(&result, "$_[0] inside an anonymous sub");
    Ok(())
}
