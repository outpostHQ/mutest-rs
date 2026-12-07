use rustc_middle::ty::TyCtxt;
use rustc_session::Session;

use crate::analysis::{hir, res};
use crate::codegen::ast;
use crate::codegen::symbols::{DUMMY_SP, Ident, sym};

pub fn register(sess: &Session, krate: &mut ast::Crate) {
    let g = &sess.psess.attr_id_generator;

    // #![feature(register_tool)]
    let feature_register_tool_attr = ast::mk::attr_inner(g, DUMMY_SP,
        Ident::new(sym::feature, DUMMY_SP),
        ast::mk::attr_args_delimited(DUMMY_SP, ast::token::Delimiter::Parenthesis, ast::mk::token_stream(vec![
            ast::mk::tt_token_joint(DUMMY_SP, ast::TokenKind::Ident(sym::register_tool, ast::token::IdentKind::Normal)),
        ])),
    );
    // #![register_tool(mutest)]
    let register_tool_mutest_attr = ast::mk::attr_inner(g, DUMMY_SP,
        Ident::new(sym::register_tool, DUMMY_SP),
        ast::mk::attr_args_delimited(DUMMY_SP, ast::token::Delimiter::Parenthesis, ast::mk::token_stream(vec![
            ast::mk::tt_token_joint(DUMMY_SP, ast::TokenKind::Ident(sym::mutest, ast::token::IdentKind::Normal)),
        ])),
    );
    // #![feature(super_let)], used by the bindings of substitution arms.
    let feature_super_let_attr = ast::mk::attr_inner(g, DUMMY_SP,
        Ident::new(sym::feature, DUMMY_SP),
        ast::mk::attr_args_delimited(DUMMY_SP, ast::token::Delimiter::Parenthesis, ast::mk::token_stream(vec![
            ast::mk::tt_token_joint(DUMMY_SP, ast::TokenKind::Ident(sym::super_let, ast::token::IdentKind::Normal)),
        ])),
    );

    krate.attrs.push(feature_register_tool_attr);
    krate.attrs.push(register_tool_mutest_attr);
    krate.attrs.push(feature_super_let_attr);
}

pub fn ignore<'tcx>(attrs: impl IntoIterator<Item = &'tcx hir::Attribute>) -> bool {
    attrs.into_iter().any(|attr| hir::attr::is_word_attr(attr, Some(sym::mutest), sym::ignore))
}

/// Whether mutations skip the expression and its parts: it is `#[mutest::ignore]`d, or a call of std that only sizes an
/// allocation, such as `Vec::with_capacity(n)` or `v.reserve(n)`, as no test can detect a mutation in it.
pub fn ignore_expr<'tcx>(tcx: TyCtxt<'tcx>, expr: &'tcx hir::Expr<'tcx>) -> bool {
    let sizing: &[&str] = match expr.kind { hir::ExprKind::Call(_, [_]) => &["with_capacity"], hir::ExprKind::MethodCall(_, _, [_], _) => &["reserve", "reserve_exact", "shrink_to"], _ => &[] };
    let sizes = |(callee, _): (hir::DefId, _)| matches!(tcx.crate_name(callee.krate), sym::alloc | sym::std) && sizing.contains(&tcx.item_name(callee).as_str());
    ignore(tcx.hir_attrs(expr.hir_id)) || (!sizing.is_empty() && res::callee(tcx.typeck(expr.hir_id.owner.def_id), expr).is_some_and(sizes))
}

pub fn skip<'tcx>(attrs: impl IntoIterator<Item = &'tcx hir::Attribute>) -> bool {
    attrs.into_iter().any(|attr| hir::attr::is_word_attr(attr, Some(sym::mutest), sym::skip))
}

/// Removes tool attributes, such as `#[clippy::format_args]`, from `#[macro_export]` macros. rustc defines such a macro
/// one expansion round late, so with no macro call left in the crate root, an import of the macro stays unresolved.
pub fn strip_from_exported_macros(krate: &mut ast::Crate) {
    struct ExportedMacroToolAttrStripper;

    impl ast::mut_visit::MutVisitor for ExportedMacroToolAttrStripper {
        fn visit_item(&mut self, item: &mut ast::Item) {
            if let ast::ItemKind::MacroDef(_, macro_def) = &item.kind && macro_def.macro_rules && ast::attr::contains_name(&item.attrs, sym::macro_export) {
                // Only tool attributes have paths with more than one segment.
                item.attrs.retain(|attr| !matches!(&attr.kind, ast::AttrKind::Normal(normal) if normal.item.path.segments.len() > 1));
            }
            ast::mut_visit::walk_item(self, item);
        }
    }

    ast::mut_visit::MutVisitor::visit_crate(&mut ExportedMacroToolAttrStripper, krate);
}
