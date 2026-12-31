//! The shape rules no compiler lint enforces: no tuple types or tuple
//! values (a tuple used only as a `match` scrutinee aside), no `dyn` trait
//! objects, no `impl Trait` types (owner rules, CLAUDE.md "The Safety
//! Doctrine" R0 and R8). Parsing with `syn` sees through line breaks and
//! nesting that hide a construct from a grep.

use proc_macro2::Span;
use syn::spanned::Spanned;
use syn::visit::{self, Visit};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShapeRule {
    TupleType,
    TupleExpression,
    TraitObject,
    AnonymousImplTrait,
    StringError,
    PrimitiveDomainParameter,
    PrimitiveDomainField,
    BooleanMode,
}

impl core::fmt::Display for ShapeRule {
    fn fmt(&self, out: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        out.write_str(match self {
            Self::TupleType => "a tuple type",
            Self::TupleExpression => "a tuple expression",
            Self::TraitObject => "a `dyn` trait object",
            Self::AnonymousImplTrait => "an `impl Trait` type",
            Self::StringError => "a text error in Result",
            Self::PrimitiveDomainParameter => "a primitive parameter with domain units",
            Self::PrimitiveDomainField => "a primitive field with domain units",
            Self::BooleanMode => "a boolean mode or permission",
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceLine(usize);

impl SourceLine {
    pub fn get(self) -> usize {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceColumn(usize);

impl SourceColumn {
    pub fn get(self) -> usize {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceSpan {
    line: SourceLine,
    column: SourceColumn,
}

impl SourceSpan {
    pub fn line(self) -> SourceLine {
        self.line
    }

    pub fn column(self) -> SourceColumn {
        self.column
    }
}

/// One construct the rules refuse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShapeFinding {
    span: SourceSpan,
    rule: ShapeRule,
}

impl ShapeFinding {
    pub fn span(self) -> SourceSpan {
        self.span
    }

    pub fn rule(self) -> ShapeRule {
        self.rule
    }
}

#[derive(Debug)]
pub enum ShapeError {
    Parse(syn::Error),
}

impl core::fmt::Display for ShapeError {
    fn fmt(&self, out: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Parse(source) => source.fmt(out),
        }
    }
}

impl std::error::Error for ShapeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Parse(source) => Some(source),
        }
    }
}

enum Rules {
    ExistingDoctrine,
    DomainInventory,
}

pub fn check_source(source: &str) -> Result<Vec<ShapeFinding>, ShapeError> {
    scan(source, Rules::ExistingDoctrine)
}

pub fn check_domain_source(source: &str) -> Result<Vec<ShapeFinding>, ShapeError> {
    scan(source, Rules::DomainInventory)
}

fn scan(source: &str, rules: Rules) -> Result<Vec<ShapeFinding>, ShapeError> {
    let file = syn::parse_file(source).map_err(ShapeError::Parse)?;
    let mut finder = Finder {
        findings: Vec::new(),
        rules,
    };
    finder.visit_file(&file);
    Ok(finder.findings)
}

struct Finder {
    findings: Vec<ShapeFinding>,
    rules: Rules,
}

impl Finder {
    fn found(&mut self, span: Span, rule: ShapeRule) {
        let start = span.start();
        self.findings.push(ShapeFinding {
            span: SourceSpan {
                line: SourceLine(start.line),
                column: SourceColumn(start.column),
            },
            rule,
        });
    }
}

fn last_type(ty: &syn::Type) -> Option<&syn::Ident> {
    match ty {
        syn::Type::Path(path) => path.path.segments.last().map(|segment| &segment.ident),
        syn::Type::Reference(reference) => last_type(&reference.elem),
        _ => None,
    }
}

fn domain_rule(name: &syn::Ident, ty: &syn::Type, primitive: ShapeRule) -> Option<ShapeRule> {
    let name = name.to_string();
    let ty = last_type(ty)?.to_string();
    if ty == "bool" {
        return matches!(
            name.as_str(),
            "readonly"
                | "read_only"
                | "writable"
                | "repair"
                | "extended"
                | "overwrite"
                | "resizing"
        )
        .then_some(ShapeRule::BooleanMode);
    }
    let numeric = matches!(
        ty.as_str(),
        "u8" | "u16" | "u32" | "u64" | "usize" | "i8" | "i16" | "i32" | "i64" | "isize"
    );
    let domain = name.split('_').any(|word| {
        matches!(
            word,
            "lba"
                | "offset"
                | "address"
                | "addr"
                | "capacity"
                | "sectors"
                | "ticks"
                | "cycles"
                | "instruction"
                | "instructions"
                | "sector"
                | "irq"
                | "port"
                | "slot"
        )
    });
    (numeric && domain).then_some(primitive)
}

impl<'ast> Visit<'ast> for Finder {
    fn visit_signature(&mut self, node: &'ast syn::Signature) {
        if matches!(self.rules, Rules::DomainInventory) && node.abi.is_none() {
            for arg in &node.inputs {
                if let syn::FnArg::Typed(argument) = arg {
                    if let syn::Pat::Ident(name) = &*argument.pat {
                        if let Some(rule) = domain_rule(
                            &name.ident,
                            &argument.ty,
                            ShapeRule::PrimitiveDomainParameter,
                        ) {
                            self.found(argument.span(), rule);
                        }
                    }
                }
            }
        }
        visit::visit_signature(self, node);
    }

    fn visit_field(&mut self, node: &'ast syn::Field) {
        if matches!(self.rules, Rules::DomainInventory) {
            if let Some(name) = &node.ident {
                if let Some(rule) = domain_rule(name, &node.ty, ShapeRule::PrimitiveDomainField) {
                    self.found(node.span(), rule);
                }
            }
        }
        visit::visit_field(self, node);
    }

    fn visit_type_path(&mut self, node: &'ast syn::TypePath) {
        if matches!(self.rules, Rules::DomainInventory) {
            if let Some(result) = node
                .path
                .segments
                .last()
                .filter(|segment| segment.ident == "Result")
            {
                if let syn::PathArguments::AngleBracketed(arguments) = &result.arguments {
                    if let Some(syn::GenericArgument::Type(error)) = arguments.args.iter().nth(1) {
                        if last_type(error).is_some_and(|name| name == "String" || name == "str") {
                            self.found(error.span(), ShapeRule::StringError);
                        }
                    }
                }
            }
        }
        visit::visit_type_path(self, node);
    }

    fn visit_type_tuple(&mut self, node: &'ast syn::TypeTuple) {
        if !node.elems.is_empty() {
            self.found(node.span(), ShapeRule::TupleType);
        }
        visit::visit_type_tuple(self, node);
    }

    fn visit_expr_tuple(&mut self, node: &'ast syn::ExprTuple) {
        if !node.elems.is_empty() {
            self.found(node.span(), ShapeRule::TupleExpression);
        }
        visit::visit_expr_tuple(self, node);
    }

    fn visit_expr_match(&mut self, node: &'ast syn::ExprMatch) {
        // A tuple that exists only to be matched on is no data shape: its
        // elements are still checked, the tuple itself is not.
        match &*node.expr {
            syn::Expr::Tuple(tuple) => {
                for element in &tuple.elems {
                    self.visit_expr(element);
                }
            }
            other => self.visit_expr(other),
        }
        for arm in &node.arms {
            self.visit_arm(arm);
        }
    }

    fn visit_type_trait_object(&mut self, node: &'ast syn::TypeTraitObject) {
        self.found(node.span(), ShapeRule::TraitObject);
        visit::visit_type_trait_object(self, node);
    }

    fn visit_type_impl_trait(&mut self, node: &'ast syn::TypeImplTrait) {
        self.found(node.span(), ShapeRule::AnonymousImplTrait);
        visit::visit_type_impl_trait(self, node);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn whats(source: &str) -> Vec<String> {
        check_source(source)
            .unwrap()
            .into_iter()
            .map(|finding| finding.rule().to_string())
            .collect()
    }

    #[test]
    fn tuples_in_types_and_values_are_found() {
        assert_eq!(whats("fn f() -> (u8, u8) { todo!() }"), ["a tuple type"]);
        assert_eq!(whats("struct S { pairs: Vec<(u8, u8)> }"), ["a tuple type"]);
        assert_eq!(
            whats("fn f() { let pair = (1, 2); }"),
            ["a tuple expression"]
        );
        assert_eq!(
            whats("fn f(v: &[u8]) { let _ = v.iter().map(|b| (b, b)); }"),
            ["a tuple expression"]
        );
    }

    #[test]
    fn the_unit_type_and_a_match_scrutinee_are_not_tuples() {
        assert_eq!(whats("fn f() -> () {}"), Vec::<String>::new());
        assert_eq!(
            whats(
                "fn f(a: Option<u8>, b: Option<u8>) -> u8 { match (a, b) { (Some(x), Some(y)) => x ^ y, _ => 0 } }"
            ),
            Vec::<String>::new()
        );
        assert_eq!(
            whats(
                "fn f(v: &[u8]) { for (i, b) in v.iter().enumerate() { let _ = i; let _ = b; } }"
            ),
            Vec::<String>::new()
        );
    }

    #[test]
    fn dyn_and_impl_trait_are_found() {
        assert_eq!(whats("fn f(x: &dyn Fn()) {}"), ["a `dyn` trait object"]);
        assert_eq!(
            whats("fn f() -> impl Iterator<Item = u8> { 0..1 }"),
            ["an `impl Trait` type"]
        );
    }

    #[test]
    fn a_finding_names_its_line() {
        let findings = check_source("fn a() {}\nfn b() -> (u8, u8) { todo!() }\n").unwrap();
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].span().line().get(), 2);
    }
}

#[cfg(test)]
mod domain_tests {
    use super::*;

    #[test]
    fn typed_diagnostics_distinguish_tuples_and_string_errors() {
        let findings =
            check_domain_source("pub fn f() -> Result<(u8, u8), String> { todo!() }").unwrap();
        assert_eq!(
            findings
                .iter()
                .copied()
                .map(ShapeFinding::rule)
                .collect::<Vec<_>>(),
            [ShapeRule::StringError, ShapeRule::TupleType]
        );
        assert_eq!(findings[0].span().line().get(), 1);
    }
}

#[derive(serde::Deserialize, PartialEq, Eq)]
#[serde(transparent)]
struct WorkspaceId(String);

#[derive(serde::Deserialize)]
struct WorkspacePackage {
    id: WorkspaceId,
    manifest_path: std::path::PathBuf,
}

#[derive(serde::Deserialize)]
struct WorkspaceMetadata {
    packages: Vec<WorkspacePackage>,
    workspace_members: Vec<WorkspaceId>,
}

#[derive(Debug)]
pub(crate) enum InventoryError {
    Launch(std::io::Error),
    MetadataCommand(std::process::ExitStatus),
    Decode(serde_json::Error),
    Source {
        path: std::path::PathBuf,
        source: std::io::Error,
    },
    Parse {
        path: std::path::PathBuf,
        source: ShapeError,
    },
}

impl core::fmt::Display for InventoryError {
    fn fmt(&self, out: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Launch(source) => write!(out, "launching cargo metadata: {source}"),
            Self::MetadataCommand(status) => write!(out, "cargo metadata failed with {status}"),
            Self::Decode(source) => write!(out, "reading workspace metadata: {source}"),
            Self::Source { path, source } => write!(out, "{}: {source}", path.display()),
            Self::Parse { path, source } => write!(out, "{}: {source}", path.display()),
        }
    }
}

/// Report candidates across Cargo workspace members. Unit semantics and
/// external wire boundaries still need a review by the owning subsystem.
pub(crate) fn workspace_inventory(root: &std::path::Path) -> Result<(), InventoryError> {
    let output = std::process::Command::new("cargo")
        .current_dir(root)
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .output()
        .map_err(InventoryError::Launch)?;
    if !output.status.success() {
        return Err(InventoryError::MetadataCommand(output.status));
    }
    let metadata: WorkspaceMetadata =
        serde_json::from_slice(&output.stdout).map_err(InventoryError::Decode)?;
    for package in metadata.packages {
        if let Some(dir) = package.manifest_path.parent() {
            if metadata.workspace_members.contains(&package.id) {
                for source in ["build.rs", "src", "tests", "examples", "benches"] {
                    inspect_inventory_path(root, &dir.join(source))?;
                }
            }
        }
    }
    Ok(())
}

fn inspect_inventory_path(
    root: &std::path::Path,
    path: &std::path::Path,
) -> Result<(), InventoryError> {
    let io = |source| InventoryError::Source {
        path: path.to_owned(),
        source,
    };
    let kind = match path.symlink_metadata() {
        Ok(meta) => meta.file_type(),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(source) => return Err(io(source)),
    };
    if kind.is_dir() {
        let mut children = Vec::new();
        for entry in path.read_dir().map_err(io)? {
            children.push(entry.map_err(io)?.path());
        }
        children.sort_unstable();
        for child in children {
            inspect_inventory_path(root, &child)?;
        }
    } else if kind.is_file() && path.extension().is_some_and(|extension| extension == "rs") {
        let source = std::fs::read_to_string(path).map_err(io)?;
        let findings = check_domain_source(&source).map_err(|source| InventoryError::Parse {
            path: path.to_owned(),
            source,
        })?;
        let relative = path.strip_prefix(root).unwrap_or(path);
        for finding in findings {
            let span = finding.span();
            println!(
                "{}:{}:{} {}",
                relative.display(),
                span.line().get(),
                span.column().get(),
                finding.rule(),
            );
        }
    }
    Ok(())
}
