use rustc_data_structures::thin_vec::{ThinVec, thin_vec};

use crate::codegen::ast;
use crate::codegen::symbols::{Ident, Span, Symbol, path, sym};

/// `{ extern crate mutest_runtime; mutest_runtime::$f($args) }`
fn mk_runtime_call_expr(sp: Span, f: ast::Path, args: ThinVec<Box<ast::Expr>>) -> Box<ast::Expr> {
    ast::mk::expr_block(ast::mk::block(sp, thin_vec![
        ast::mk::stmt_item(sp, ast::mk::item_extern_crate(sp, sym::mutest_runtime, None)),
        ast::mk::stmt_expr(ast::mk::expr_call_path(sp, ast::mk::path_local(f), args)),
    ]))
}

pub fn mk_is_test_thread_active_expr(sp: Span) -> Box<ast::Expr> {
    mk_runtime_call_expr(sp, path::is_test_thread_active(sp), thin_vec![])
}

/// `{ extern crate mutest_runtime; mutest_runtime::loop_goes_on(&mut $runs, &crate::mutest_generated::LOOPS[$idx]) }`
pub fn mk_loop_goes_on_expr(sp: Span, runs: Ident, idx: usize) -> Box<ast::Expr> {
    let record = ast::mk::expr(sp, ast::ExprKind::Index(ast::mk::expr_path(path::LOOPS(sp)), ast::mk::expr_usize(sp, idx), sp));
    let runs = ast::mk::expr_addr_of(sp, ast::BorrowKind::Ref, ast::Mutability::Mut, ast::mk::expr_ident(sp, runs));
    mk_runtime_call_expr(sp, path::loop_goes_on(sp), thin_vec![runs, ast::mk::expr_ref(sp, record)])
}

pub fn mk_test_thread_cancel_expr(sp: Span) -> Box<ast::Expr> {
    // panic!($panic_message)
    let panic_message = "test thread no longer active: exiting after timeout";
    ast::mk::expr(sp, ast::ExprKind::MacCall(Box::new(ast::MacCall {
        path: path::panic(sp),
        args: Box::new(ast::DelimArgs {
            dspan: ast::tokenstream::DelimSpan::from_single(sp),
            delim: ast::token::Delimiter::Parenthesis,
            tokens: ast::mk::token_stream(vec![
                ast::mk::tt_token_alone(sp, ast::TokenKind::lit(ast::token::LitKind::Str, Symbol::intern(panic_message), None)),
            ]),
        })
    })))
}
