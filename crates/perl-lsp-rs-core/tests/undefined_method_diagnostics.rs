//! Integration tests for PL306 — undefined method calls on a known in-file class.
//!
//! Issue #18771: `$inv->find_skku(...)` (typo of `find_sku`) currently produces
//! an empty diagnostic set even though hover/definition already know the method
//! table. These tests pin the conservative in-file warning.

use std::sync::Arc;

use perl_lsp_rs_core::providers::diagnostics::{Diagnostic, DiagnosticsProvider};
use perl_parser::Parser;
use perl_tdd_support::must_some;

fn diagnostics_for(source: &str) -> Vec<Diagnostic> {
    let output = Parser::new(source).parse_with_recovery();
    let ast = Arc::new(output.ast);
    DiagnosticsProvider::new().get_diagnostics(&ast, &output.diagnostics, source, None)
}

fn pl306(source: &str) -> Vec<Diagnostic> {
    diagnostics_for(source).into_iter().filter(|d| d.code.as_deref() == Some("PL306")).collect()
}

#[track_caller]
fn assert_silent(source: &str) {
    let diags = pl306(source);
    assert!(diags.is_empty(), "valid code must not emit PL306: {diags:?}\n{source}");
}

/// Two calls to the same absent method, on a class name and on a constructor
/// result, in a file that otherwise contains `extra`.
fn closed_class_with(extra: &str) -> String {
    format!(
        "package Inventory;\nuse strict; use warnings;\nuse Carp;\n\
         sub new {{ bless {{}}, shift }}\nsub find_sku {{ }}\n{extra}\n\
         package main;\nInventory->find_skku;\nmy $inv = Inventory->new;\n$inv->find_skku;\n"
    )
}

/// The control for every `closed_class_with` case below: without the extra line
/// the mistake is certain and both calls are reported.
#[test]
fn certain_mistake_on_plain_class_is_reported() {
    for extra in [
        "",
        "use constant LIMIT => 3;",
        "use List::Util qw(sum max);",
        "use Data::Dumper; use POSIX_ISH ();\n".split(" use POSIX").next().unwrap_or(""),
        "our @ISA = ();",
        "*alias = \\&find_sku;",
        "eval { find_sku() };",
        "print 'VISA DISABLED';",
        "use constant { LIMIT => 3, 'NAMES' => [map { $_ } 1, 2], };",
        "package Base; sub base { } package Inventory; our @ISA = ('Base');",
        "package Base; sub base { } package Inventory; use parent -norequire, 'Base';",
    ] {
        let source = closed_class_with(extra);
        assert_eq!(pl306(&source).len(), 2, "both calls are certain mistakes:\n{source}");
    }
}

/// Everything here could give `Inventory` the method at run time (#19908).
#[test]
fn class_that_could_gain_the_method_is_silent() {
    for extra in [
        // Frameworks and modules that generate methods or set a parent.
        "use Moo;",
        "use Moose;",
        "use Mojo::Base 'Base1';",
        "use Mojo::Base -base;",
        "use Test2::Util::HashBase qw(name);",
        "use Class::Accessor 'antlers';",
        "use Some::Unknown::Module;",
        // Ancestry this file does not settle.
        "use parent 'Elsewhere';",
        "use base qw(Elsewhere);",
        "use parent @parents;",
        "our @ISA = ('Elsewhere');",
        "our @ISA = @parents;",
        "push @ISA, 'Elsewhere';",
        "push @Inventory::ISA, $parent;",
        "@{'Inventory::ISA'} = ('Elsewhere');",
        // Methods defined at run time.
        "*{'find_' . $name} = sub { };",
        "for my $n (@names) { no strict 'refs'; *$n = sub { }; }",
        "{ no strict 'refs'; *{\"Inventory::$_\"} = sub { } for @names; }",
        "local *find_skku = sub { };",
        "*Inventory::find_skku = sub { };",
        "eval \"sub $name { }\";",
        "do './more.pl';",
        "require './more.pl';",
        "require Inventory::More;",
        "$Inventory::{find_skku} = sub { };",
        "sub AUTOLOAD { }",
        "sub Inventory::AUTOLOAD { }",
        "sub UNIVERSAL::find_skku { }",
        "for ($code) { eval }",
        "evalbytes $code;",
        "$text =~ s/x/$code/ee;",
        "my $stash = \\%{'Inventory::'}; $stash->{$name} = sub { };",
        "$::{'Inventory::'}{$name} = sub { };",
        "use constant { map { $_ => 1 } @names };",
        "use constant { %names };",
        "use constant \\%names;",
        "require constant; constant->import($name, 1);",
        "use UNIVERSAL::moniker;",
        "push @UNIVERSAL::ISA, 'Helper';",
        "@UNIVERSAL::ISA = ('Helper');",
        "*Inventory::ISA = ['Helper'];",
        "*ISA = \\@Helper::ISA;",
        "require XSLoader; XSLoader::load('Inventory');",
        "bootstrap Inventory;",
        // The class is another file's; this one only reopens it.
        "package main; use Inventory;",
        // The name is defined on another class, imported, or checked first.
        "package Special; our @ISA = ('Inventory'); sub find_skku { }",
        "sub Inventory::find_skku { }",
        "use List::Util qw(find_skku);",
        "use constant find_skku => 1;",
        "use constant { find_skku => 1 };",
        "Inventory->can('find_skku') or exit;",
    ] {
        assert_silent(&closed_class_with(extra));
    }
}

/// A bareword naming a visible sub is a function call, not a class (#19908).
#[test]
fn function_call_receiver_is_silent() {
    assert_silent(
        r#"package request;
sub new { }
package App;
sub request { return $_[0]{request} }
sub demo { request->data }
"#,
    );
}

/// The scalar's class is unknown once anything else may have set it.
#[test]
fn receiver_that_may_hold_another_class_is_silent() {
    for body in [
        "my $x = Old->new; if ($c) { $x = $other; } $x->missing;",
        "my $x = Old->new; $x = $other if $c; $x->missing;",
        "my $x = Old->new; while ($x) { $x->missing; $x = $x->{next}; }",
        "my $x = Old->new; ($x) = @_; $x->missing;",
        "my $x = Old->new; { my ($x) = @_; $x->missing; }",
        "my $x = Old->new; { my $x; $x->missing; }",
        "my $x = Old->new; for my $x (@list) { $x->missing; }",
        "my $x = Old->new; for $x (@list) { $x->missing; }",
        "my $x = Old->new; bless $x, $c; $x->missing;",
        "my $x = Old->new; my $f = sub { my $x = shift; $x->missing; };",
        "my $x = $c ? Old->new : $other; $x->missing;",
    ] {
        assert_silent(&format!(
            "package Old;\nsub new {{ bless {{}}, shift }}\npackage Demo;\nsub demo {{\n{body}\n}}\n"
        ));
    }
}

/// `Shop->new` may return anything unless the constructor visibly blesses into
/// its own class.
#[test]
fn constructor_that_may_return_another_class_is_silent() {
    let file = |package: &str| {
        format!("use IO::File;\n{package}\npackage main;\nmy $shop = Shop->new;\n$shop->missing;\n")
    };
    for constructor in [
        "package Shop; sub new { return IO::File->new('x') }",
        "package Shop; sub new { my ($class) = @_; my $fh = IO::File->new; return $fh }",
        "package Shop; sub new { my ($class, $type) = @_; bless {}, $type || $class }",
        "package Shop; sub new { my ($class, $type) = @_; $class = $type if $type; bless {}, $class }",
        "package Shop; sub new { my $class = shift; $class .= '::Big'; bless {}, $class }",
        "package Shop; sub new { bless {}, 'Other' }",
        "package Shop; our $one; sub new { $one }",
        "package Shop; sub new { my $class = shift; return $_[0] if $_[0]; bless {}, $class }",
        "package Shop; sub new { my $self = bless {}, shift; $self = $_[0]; $self }",
        "package Shop; *new = sub { bless {}, shift };",
        "package Shop; sub new { bless {}, shift } sub grow { my $self = shift; bless $self, 'Big' }",
        "package Base; sub new { $_[1] } package Shop; our @ISA = ('Base');",
        "package Base; sub new { $_[1] } package Shop; our @ISA = ('Base'); \
         sub new { my $class = shift; return $class->SUPER::new(@_) }",
    ] {
        assert_silent(&file(constructor));
    }
    for constructor in [
        "package Shop; sub new { bless {}, shift }",
        "package Shop; sub new { return bless {}, __PACKAGE__ }",
        "package Shop; sub new { my ($class, %args) = @_; return bless { %args }, $class; }",
        "package Shop; sub new { my $proto = shift; my $class = ref($proto) || $proto; \
         my $self = {}; bless($self, $class); $self->init; return $self; } sub init { }",
        "package Base; sub new { my $class = shift; my $self = {}; bless $self, $class; $self } \
         package Shop; use parent -norequire, 'Base'; \
         sub new { my $class = shift; my $self = $class->SUPER::new(@_); return $self }",
    ] {
        let source = file(constructor);
        assert_eq!(pl306(&source).len(), 1, "Shop->new is certain:\n{source}");
    }
}

/// Another variable of the same name is a different receiver.
#[test]
fn same_name_in_another_binding_is_silent() {
    for code in [
        "sub f($o) { $o->missing }",
        "my $f = sub ($o) { $o->missing };",
        "try { f() } catch ($o) { $o->missing }",
        "for my ($k, $o) (%h) { $o->missing }",
        "sub g { state $o = other(); $o->missing }",
        "while (my $o = shift @list) { $o->missing }",
        "if (my $o = shift @list) { $o->missing }",
        "{ open(my $o, '<', 'x'); $o->missing; }",
        "{ local $o = other(); $o->missing; }",
        // The same variable, changed out of sight.
        "$_ = other() for $o; $o->missing;",
        "my $r = \\$o; $$r = other(); $o->missing;",
        "sub set { $main::o = other() } set(); $o->missing;",
        // The caller handles the failure.
        "eval { $o->missing; 1 } or warn $@;",
        "my $name = 'miss' . 'ing'; if ($o->can($name)) { $o->missing }",
    ] {
        assert_silent(&format!(
            "use v5.36;\npackage Shop {{ sub new {{ bless {{}}, shift }} }}\n\
             my $o = Shop->new;\n{code}\n"
        ));
    }
    let inner = "package Shop { sub new { bless {}, shift } }\n\
                 if (my $o = Shop->new) { $o->missing }\n$o->missing;\n";
    assert_eq!(pl306(inner).len(), 1, "only the inner scalar is a Shop:\n{inner}");
}

#[test]
fn chained_constructor_call_is_reported() {
    let source = "package Shop { sub new { bless {}, shift } }\nShop->new->missing;\n";
    assert_eq!(pl306(source).len(), 1, "Shop->new is a Shop: {:?}", pl306(source));
}

/// Without its constructor here, a class may be one that another file defines
/// and this file only adds to.
#[test]
fn class_that_may_only_be_reopened_is_silent() {
    assert_silent("package Shop;\nsub part { Shop->original }\n1;\n");
    assert_silent(
        "use Some::Module;\npackage Some::Class;\nsub extra { }\nSome::Class->original;\n",
    );
    let own = "use Some::Module;\n{ package Mine; sub new { bless {}, shift } }\nMine->missing;\n";
    assert_eq!(pl306(own).len(), 1, "Mine is fully visible: {:?}", pl306(own));
}

/// Unknown code that is handed the class or the object can extend it.
#[test]
fn class_handed_to_unknown_code_is_silent() {
    let file = |call: &str| {
        format!(
            "use Some::Module;\n{{ package Mine; sub new {{ bless {{}}, shift }} }}\n\
             my $x = Mine->new;\n{call}\n$x->missing;\n"
        )
    };
    assert_eq!(pl306(&file("")).len(), 1, "the control must be reported");
    for call in [
        "monkey_patch 'Mine', $name => sub { };",
        "monkey_patch(Mine => $name => sub { });",
        "mock Mine => (add => [$name => sub { }]);",
        "Some::Module->apply_to_package('Mine');",
        "Some::Module->apply_to_object($x);",
        "extend_object($x);",
        "extend_objects([$x]);",
        "my %all = (one => $x); extend_objects(\\%all);",
        "for my $class (qw(Mine)) { monkey_patch $class, $name => sub { }; }",
        "my $class = 'Mine'; monkey_patch $class, $name => sub { };",
        "install_sub({ into => 'Mine', as => $name, code => sub { } });",
        "use Some::Extension 'Mine';",
        "Some::Module->import('Mine');",
        "generate missing => 1;",
        "fun missing($c) { 1 }",
    ] {
        assert_silent(&file(call));
    }
}

#[test]
fn package_statement_ends_with_its_block() {
    let source = r#"{ package Inner; sub new { bless {}, shift } }
sub helper { }
Inner->missing;
"#;
    assert_eq!(pl306(source).len(), 1, "Inner is fully visible: {:?}", pl306(source));
    assert_silent("{ package Inner; sub new { } }\n*missing = sub { };\nInner->missing;\n");
}

fn inventory_with_call(call: &str) -> String {
    format!(
        r#"package Inventory;
sub new {{ bless {{}}, shift }}
sub find_sku {{ my ($self, $sku) = @_; return $sku; }}
sub demo {{
    my $inv = Inventory->new;
    {call}
}}
"#
    )
}

#[test]
fn typo_method_on_constructor_receiver_emits_pl306() {
    let source = inventory_with_call("$inv->find_skku('GIZMO-B');");
    let diags = pl306(&source);
    assert_eq!(diags.len(), 1, "typo of a known method must emit PL306: {diags:?}");
    assert!(
        diags[0].message.contains("find_skku"),
        "PL306 must name the missing method: {}",
        diags[0].message
    );
    assert!(
        diags[0].message.contains("Inventory"),
        "PL306 must name the inferred class: {}",
        diags[0].message
    );
    assert!(
        diags[0].message.contains("runtime") || diags[0].message.contains("may be resolved"),
        "PL306 must acknowledge dynamic dispatch: {}",
        diags[0].message
    );
    let needle = "find_skku";
    let call_at = must_some(source.find(needle));
    let (start, end) = diags[0].range;
    assert!(
        start <= call_at && end >= call_at + needle.len(),
        "PL306 range {start}..{end} should cover `{needle}`"
    );
}

#[test]
fn known_method_on_constructor_receiver_is_silent() {
    let source = inventory_with_call("$inv->find_sku('GIZMO-B');");
    assert!(pl306(&source).is_empty(), "a method present in the class table must not warn");
}

#[test]
fn static_package_unknown_method_emits_pl306() {
    let source = r#"package Inventory;
sub new { bless {}, shift }
sub find_sku { }
Inventory->find_skku('x');
"#;
    let diags = pl306(source);
    assert_eq!(diags.len(), 1, "Class->unknown must emit PL306: {diags:?}");
}

#[test]
fn static_package_known_method_is_silent() {
    let source = r#"package Inventory;
sub find_sku { }
Inventory->find_sku('x');
"#;
    assert!(pl306(source).is_empty(), "Class->known must not warn");
}

/// `$self` may be an instance of a subclass this file never mentions, so a
/// base class calling a method its subclasses define is valid (#19908).
#[test]
fn self_receiver_unknown_method_is_silent() {
    let source = r#"package Inventory;
sub find_sku { }
sub demo {
    my ($self) = @_;
    $self->hook_for_subclasses();
}
sub shifted {
    my $self = shift;
    $self->hook_for_subclasses();
}
"#;
    assert_silent(source);
}

#[test]
fn universal_methods_are_silent() {
    let source = r#"package Inventory;
sub new { bless {}, shift }
sub demo {
    my $inv = Inventory->new;
    $inv->can('find_sku');
    $inv->isa('Inventory');
    $inv->DOES('Inventory');
    $inv->VERSION();
}
"#;
    assert!(pl306(source).is_empty(), "UNIVERSAL methods must not warn: {:?}", pl306(source));
}

#[test]
fn autoload_suppresses_missing_method() {
    let source = r#"package Inventory;
sub AUTOLOAD { }
sub demo {
    my ($self) = @_;
    $self->find_skku();
}
"#;
    assert!(
        pl306(source).is_empty(),
        "AUTOLOAD means the call may resolve at runtime: {:?}",
        pl306(source)
    );
}

#[test]
fn unknown_receiver_is_silent() {
    let source = r#"package Inventory;
sub find_sku { }
sub demo {
    my $inv = shift;
    $inv->find_skku('x');
}
"#;
    assert!(pl306(source).is_empty(), "an untyped receiver must not warn: {:?}", pl306(source));
}

#[test]
fn dynamic_method_name_is_silent() {
    let source = r#"package Inventory;
sub find_sku { }
sub demo {
    my ($self, $name) = @_;
    $self->$name();
}
"#;
    assert!(pl306(source).is_empty(), "dynamic $obj->$name must not warn: {:?}", pl306(source));
}

#[test]
fn external_parent_suppresses_missing_method() {
    let source = r#"package Child;
use parent 'External::Parent';
sub demo {
    my ($self) = @_;
    $self->not_defined_here();
}
"#;
    assert!(
        pl306(source).is_empty(),
        "inheritance from an unseen parent is unknown, not missing: {:?}",
        pl306(source)
    );
}

#[test]
fn in_file_parent_method_is_silent() {
    let source = r#"package Parent;
sub inherited { }

package Child;
use parent 'Parent';
sub demo {
    my ($self) = @_;
    $self->inherited();
}
"#;
    assert!(
        pl306(source).is_empty(),
        "in-file inherited method must not warn: {:?}",
        pl306(source)
    );
}

#[test]
fn in_file_parent_unknown_method_emits_pl306() {
    let source = r#"package Parent;
sub new { bless {}, shift }

package Child;
use parent -norequire, 'Parent';
Child->missing_everywhere();
"#;
    let diags = pl306(source);
    assert_eq!(
        diags.len(),
        1,
        "a method absent from the in-file inheritance chain must emit PL306: {diags:?}"
    );
}

#[test]
fn moo_generated_accessor_is_silent() {
    let source = r#"package Item;
use Moo;
has 'sku' => (is => 'ro');
sub demo {
    my ($self) = @_;
    $self->sku();
}
"#;
    assert!(
        pl306(source).is_empty(),
        "Moo has-generated accessor must not warn: {:?}",
        pl306(source)
    );
}

/// Moo and its extensions generate methods this file does not show (#19908).
#[test]
fn moo_unknown_method_is_silent() {
    assert_silent(
        r#"package Item;
use Moo;
has 'sku' => (is => 'ro', handles => 'Role');
package main;
my $item = Item->new;
$item->generated();
Item->meta;
"#,
    );
}

#[test]
fn constructor_new_on_moo_class_is_silent() {
    let source = r#"package Item;
use Moo;
has 'sku' => (is => 'ro');
my $item = Item->new(sku => 'A');
"#;
    assert!(pl306(source).is_empty(), "Moo provides new: {:?}", pl306(source));
}

#[test]
fn warning_not_error() {
    let source = inventory_with_call("$inv->find_skku('x');");
    let diag = must_some(pl306(&source).into_iter().next());
    assert_eq!(
        diag.severity,
        perl_diagnostics::codes::DiagnosticSeverity::Warning,
        "issue #18771 requires a warning, not an error"
    );
}

#[test]
fn reassignment_clears_stale_constructor_type() {
    let source = r#"package Old;
sub new { bless {}, shift }
package Other;
sub new_from_cache { bless {}, shift }
sub send { }
package Demo;
sub demo {
    my $obj = Old->new;
    $obj = Other->new_from_cache;
    $obj->send;
}
"#;
    assert!(
        pl306(source).is_empty(),
        "reassignment must drop the old inferred class: {:?}",
        pl306(source)
    );
}

#[test]
fn inner_block_lexical_does_not_escape_scope() {
    let source = r#"package Outer;
sub new { bless {}, shift }
sub outer_only { }
package Inner;
sub new { bless {}, shift }
package Demo;
sub demo {
    my $obj = Outer->new;
    { my $obj = Inner->new; }
    $obj->outer_only;
}
"#;
    assert!(
        pl306(source).is_empty(),
        "inner block shadow must not leak inferred type: {:?}",
        pl306(source)
    );
}

#[test]
fn lexical_sub_is_not_a_package_method() {
    let source = r#"package P;
sub new { bless {}, shift }
my sub foo { }
P->foo();
"#;
    assert_eq!(
        pl306(source).len(),
        1,
        "my sub must not suppress PL306 on Package->call: {:?}",
        pl306(source)
    );
}

#[test]
fn reopened_segment_accessor_is_silent() {
    let source = r#"package Item;
use Moo;
sub demo {
    my ($self) = @_;
    $self->sku;
}
package Item;
has 'sku' => (is => 'ro');
"#;
    assert!(
        pl306(source).is_empty(),
        "accessor declared in a later package segment must not warn: {:?}",
        pl306(source)
    );
}

// ── Workspace evidence (#18771, #19908) ──
//
// The index can only silence a warning. It lists the methods it recognized in
// other files, not whether that list is complete, so a miss there is not a
// mistake.

use perl_semantic_facts::{
    AnchorId, Confidence, DefinitionCandidate, DefinitionRank, DefinitionRankReason, EntityFact,
    EntityId, EntityKind, FileId, OccurrenceFact, Provenance, RenamePlan, SafeDeletePlan, ScopeId,
    VisibleSymbol,
};
use perl_workspace::semantic::queries::{DynamicCallableEvidence, QueryContext, SemanticQueries};

/// Workspace stub whose `known_package`/`method_candidates` answers are
/// configured per test; every other query degrades to empty.
struct WorkspaceStub {
    /// `false` models a workspace with no package graph at all:
    /// `known_package` answers `None` (no data → stay silent).
    has_data: bool,
    /// Packages the simulated index knows; everything else answers
    /// `Some(false)` when `has_data`.
    known_packages: Vec<String>,
    /// `(package, method)` pairs the stub answers with one candidate.
    provided: Vec<(String, String)>,
}

impl SemanticQueries for WorkspaceStub {
    fn symbol_at(
        &self,
        _file_id: FileId,
        _byte_offset: u32,
    ) -> Option<(EntityFact, OccurrenceFact)> {
        None
    }

    fn definitions(&self, symbol: &str, _context: &QueryContext) -> Vec<DefinitionCandidate> {
        self.provided
            .iter()
            .filter(|(_, method)| method == symbol)
            .flat_map(|(package, method)| self.method_candidates(package, method))
            .collect()
    }

    fn references(&self, _entity_id: EntityId) -> Vec<OccurrenceFact> {
        Vec::new()
    }

    fn visible_symbols_at(
        &self,
        _file_id: FileId,
        _byte_offset: u32,
        _scope_id: Option<ScopeId>,
    ) -> Vec<VisibleSymbol> {
        Vec::new()
    }

    fn method_candidates(
        &self,
        receiver_package: &str,
        method_name: &str,
    ) -> Vec<DefinitionCandidate> {
        let provided = self.provided.iter().any(|(p, m)| p == receiver_package && m == method_name);
        if !provided {
            return Vec::new();
        }
        vec![DefinitionCandidate::new(
            EntityId(1),
            AnchorId(1),
            format!("{receiver_package}::{method_name}"),
            method_name.to_string(),
            Some(receiver_package.to_string()),
            EntityKind::Method,
            Provenance::ExactAst,
            Confidence::High,
            DefinitionRank::ExactQualified,
            DefinitionRankReason::ExactQualifiedName,
        )]
    }

    fn known_package(&self, package: &str) -> Option<bool> {
        if !self.has_data {
            return None;
        }
        Some(self.known_packages.iter().any(|known| known == package))
    }

    fn rename_plan(&self, entity_id: EntityId, new_name: &str) -> RenamePlan {
        RenamePlan::new(entity_id, String::new(), new_name.to_string(), vec![], vec![], vec![])
    }

    fn safe_delete_plan(&self, entity_id: EntityId) -> SafeDeletePlan {
        SafeDeletePlan::new(entity_id, String::new(), vec![], vec![])
    }

    fn dynamic_boundary_at(
        &self,
        _file_id: FileId,
        _byte_offset: u32,
        _symbol: Option<&str>,
    ) -> Option<OccurrenceFact> {
        None
    }

    fn dynamic_callable_may_be_visible_at(
        &self,
        _file_id: FileId,
        _byte_offset: u32,
        _symbol: &str,
    ) -> Option<DynamicCallableEvidence> {
        None
    }
}

/// The class lives in another file. The index not listing a method there is not
/// proof: Moo accessors, role methods and `Mojo::Base` parents are all absent
/// from it (#19908).
#[test]
fn workspace_known_class_absent_method_is_silent() {
    let source = "use Inventory;\nInventory->find_skku('GIZMO-B');\nInventory->new;\n";
    let queries = WorkspaceStub {
        has_data: true,
        known_packages: vec!["Inventory".to_string()],
        provided: vec![("Inventory".into(), "find_sku".into())],
    };
    assert!(workspace_pl306(source, &queries).is_empty());
}

/// The workspace can veto a warning the open file alone would give: another
/// file reopens the class, or defines the method on some other class.
#[test]
fn workspace_evidence_silences_in_file_miss() {
    let source = closed_class_with("");
    let stub = |provided: Vec<(String, String)>| WorkspaceStub {
        has_data: true,
        known_packages: vec!["Inventory".to_string()],
        provided,
    };
    let unrelated = stub(vec![("Inventory".into(), "find_sku".into())]);
    assert_eq!(workspace_pl306(&source, &unrelated).len(), 2, "no evidence, so both are reported");
    let elsewhere = stub(vec![("Plugin".into(), "find_skku".into())]);
    assert!(workspace_pl306(&source, &elsewhere).is_empty(), "another class defines the name");
}

fn workspace_pl306(source: &str, queries: &WorkspaceStub) -> Vec<Diagnostic> {
    let output = Parser::new(source).parse_with_recovery();
    let ast = Arc::new(output.ast);
    DiagnosticsProvider::new()
        .get_diagnostics_with_path_and_semantics(
            &ast,
            &output.diagnostics,
            source,
            None,
            &[],
            None,
            FileId(1),
            queries,
        )
        .into_iter()
        .filter(|d| d.code.as_deref() == Some("PL306"))
        .collect()
}

/// The workspace table provides the method: silent.
#[test]
fn workspace_known_class_correct_method_is_silent() {
    let source = "use Inventory;\nInventory->find_sku('GIZMO-B');\n";
    let queries = WorkspaceStub {
        has_data: true,
        known_packages: vec!["Inventory".to_string()],
        provided: vec![("Inventory".into(), "find_sku".into())],
    };
    let output = Parser::new(source).parse_with_recovery();
    let ast = Arc::new(output.ast);
    let diags = DiagnosticsProvider::new().get_diagnostics_with_path_and_semantics(
        &ast,
        &output.diagnostics,
        source,
        None,
        &[],
        None,
        FileId(1),
        &queries,
    );
    assert!(
        diags.iter().all(|d| d.code.as_deref() != Some("PL306")),
        "an indexed method must not warn: {diags:?}"
    );
}

/// The index has data but never heard of the class: stay silent — an absent
/// class is the unknown-receiver adjudication, not a missing method.
#[test]
fn workspace_unindexed_class_is_silent() {
    let source = "use Invenory;\nInvenory->anything_at_all();\n";
    let queries = WorkspaceStub { has_data: true, known_packages: vec![], provided: vec![] };
    let output = Parser::new(source).parse_with_recovery();
    let ast = Arc::new(output.ast);
    let diags = DiagnosticsProvider::new().get_diagnostics_with_path_and_semantics(
        &ast,
        &output.diagnostics,
        source,
        None,
        &[],
        None,
        FileId(1),
        &queries,
    );
    assert!(
        diags.iter().all(|d| d.code.as_deref() != Some("PL306")),
        "a class the index has never seen must not warn: {diags:?}"
    );
}

/// No workspace data at all (`known_package` → `None`): the null fallback —
/// stay silent rather than fire on every unindexed file.
#[test]
fn workspace_without_data_is_silent() {
    let source = "use Inventory;\nInventory->totally_unknown_method();\n";
    let queries = WorkspaceStub { has_data: false, known_packages: vec![], provided: vec![] };
    let output = Parser::new(source).parse_with_recovery();
    let ast = Arc::new(output.ast);
    let diags = DiagnosticsProvider::new().get_diagnostics_with_path_and_semantics(
        &ast,
        &output.diagnostics,
        source,
        None,
        &[],
        None,
        FileId(1),
        &queries,
    );
    assert!(
        diags.iter().all(|d| d.code.as_deref() != Some("PL306")),
        "without workspace data the lint must degrade to silent: {diags:?}"
    );
}

/// An indexed AUTOLOAD on the receiver class may resolve anything: silent.
#[test]
fn workspace_autoload_is_silent() {
    let source = "use Inventory;\nInventory->not_even_a_real_name();\n";
    let queries = WorkspaceStub {
        has_data: true,
        known_packages: vec!["Inventory".to_string()],
        provided: vec![("Inventory".into(), "AUTOLOAD".into())],
    };
    let output = Parser::new(source).parse_with_recovery();
    let ast = Arc::new(output.ast);
    let diags = DiagnosticsProvider::new().get_diagnostics_with_path_and_semantics(
        &ast,
        &output.diagnostics,
        source,
        None,
        &[],
        None,
        FileId(1),
        &queries,
    );
    assert!(
        diags.iter().all(|d| d.code.as_deref() != Some("PL306")),
        "AUTOLOAD means the call may resolve at runtime: {diags:?}"
    );
}
