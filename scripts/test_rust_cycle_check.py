#!/usr/bin/env python3
"""rust_cycle_check（check 19: Rust 循環依存・層逆参照・cfg 除去）の単体テスト。

テスト ID:
  SC-06: check_consistency / rust_cycle_check の check 19 静的検査
"""

from __future__ import annotations

import sys
import tempfile
import unittest
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import check_consistency as cdc  # noqa: E402
import rust_cycle_check  # noqa: E402
from _test_support import _write_text  # noqa: E402


class TestRustCycleCheck(unittest.TestCase):
    """SC-06 (check 19): Rust 循環依存・層逆参照・cfg 除去・use ツリー解決。"""

    def _assert_rust_cycles_ok(self, files: dict[str, str]) -> None:
        with tempfile.TemporaryDirectory() as td:
            src = Path(td)
            for rel, code in files.items():
                _write_text(src / rel, code)
            res = cdc.check_rust_module_cycles(src)
            self.assertEqual(res.worst(), cdc.OK, res.items)

    def _assert_rust_cycles_error(
        self,
        files: dict[str, str],
        expected_substrings: str | tuple[str, ...] | list[str] = (),
    ) -> None:
        if isinstance(expected_substrings, str):
            expected = (expected_substrings,)
        else:
            expected = tuple(expected_substrings)
        with tempfile.TemporaryDirectory() as td:
            src = Path(td)
            for rel, code in files.items():
                _write_text(src / rel, code)
            res = cdc.check_rust_module_cycles(src)
            self.assertEqual(res.worst(), cdc.ERROR, res.items)
            msgs = "\n".join(msg for _, msg in res.items)
            for sub in expected:
                self.assertIn(sub, msgs)

    def test_sc06_rust_cycle_check_reexport(self) -> None:
        # check_consistency が rust_cycle_check の公開/テスト対象シンボルを再公開すること
        self.assertIs(cdc._eval_cfg_non_test, rust_cycle_check._eval_cfg_non_test)
        self.assertIs(cdc._strip_cfg_test_items, rust_cycle_check._strip_cfg_test_items)
        self.assertIsInstance(cdc.check_rust_module_cycles(), cdc.Findings)
        self.assertEqual(rust_cycle_check.check_rust_module_cycles().worst(), rust_cycle_check.OK)

    def test_sc06_rust_cross_crate_and_core_no_tauri(self) -> None:
        # 1. src-tauri の下位共有層 util が ytb_core のドメイン層を逆参照した場合は ERROR、
        #    下位共有層（util / ports / db / model）への参照は OK
        with tempfile.TemporaryDirectory() as td:
            src = Path(td)
            _write_text(src / "lib.rs", "mod util;\n")
            _write_text(
                src / "util/webview_suspend.rs",
                "use ytb_core::util::ShutdownToken;\nuse ytb_core::ports::EventSink;\n",
            )
            f_ok = rust_cycle_check.Findings([])
            rust_cycle_check._check_single_crate_cycles(
                src, f_ok, label_prefix="[src-tauri] ", external_core_crate="ytb_core"
            )
            self.assertEqual(f_ok.worst(), rust_cycle_check.OK, f_ok.items)

            _write_text(
                src / "util/webview_suspend.rs",
                "use ytb_core::mpv::PlayerManager;\nfn f() { let _ = ytb_core::chat::POPUP_LABEL_PREFIX; }\n",
            )
            f_err = rust_cycle_check.Findings([])
            rust_cycle_check._check_single_crate_cycles(
                src, f_err, label_prefix="[src-tauri] ", external_core_crate="ytb_core"
            )
            self.assertEqual(f_err.worst(), rust_cycle_check.ERROR, f_err.items)
            joined = "\n".join(msg for _, msg in f_err.items)
            self.assertIn("mpv", joined)
            self.assertIn("chat", joined)

        # 2. ytb-core の Cargo.toml 直接依存および Cargo.lock 推移依存に tauri / webview2 が
        #    含まれていれば ERROR、非含有なら OK
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            toml_clean = root / "clean.toml"
            lock_clean = root / "clean.lock"
            _write_text(
                toml_clean,
                '[package]\nname = "ytb-core"\n[dependencies]\nserde = "1"\n',
            )
            _write_text(
                lock_clean,
                '[[package]]\nname = "ytb-core"\nversion = "0.14.0"\ndependencies = [\n "serde",\n]\n\n'
                '[[package]]\nname = "serde"\nversion = "1.0.0"\n',
            )
            f_clean = rust_cycle_check.Findings([])
            rust_cycle_check._check_ytb_core_no_tauri_deps(toml_clean, lock_clean, f_clean)
            self.assertEqual(f_clean.worst(), rust_cycle_check.OK, f_clean.items)

            toml_bad = root / "bad.toml"
            lock_bad = root / "bad.lock"
            _write_text(
                toml_bad,
                '[package]\nname = "ytb-core"\n[dependencies]\ntauri = "2"\ngpui = "=0.2.2"\n',
            )
            _write_text(
                lock_bad,
                '[[package]]\nname = "ytb-core"\nversion = "0.14.0"\ndependencies = [\n "helper",\n]\n\n'
                '[[package]]\nname = "helper"\nversion = "0.1.0"\ndependencies = [\n "tauri-plugin-notification",\n "webview2-com",\n "gpui-macros",\n]\n',
            )
            f_bad = rust_cycle_check.Findings([])
            rust_cycle_check._check_ytb_core_no_tauri_deps(toml_bad, lock_bad, f_bad)
            self.assertEqual(f_bad.worst(), rust_cycle_check.ERROR, f_bad.items)
            bad_joined = "\n".join(msg for _, msg in f_bad.items)
            self.assertIn("tauri", bad_joined)
            self.assertIn("tauri-plugin-notification", bad_joined)
            self.assertIn("webview2-com", bad_joined)
            self.assertIn("gpui", bad_joined)
            self.assertIn("gpui-macros", bad_joined)

    def test_sc06_rust_module_cycles(self) -> None:
        # 現行リポジトリの非テスト Rust コード（ytb-core / ytb-gpui / ytb-player）に循環・逆参照が無いこと
        self.assertEqual(cdc.check_rust_module_cycles().worst(), cdc.OK)

        # ytb-player 固有層（error が下位共有層、session が上位層）の許可・逆参照検出
        with tempfile.TemporaryDirectory() as td:
            p_src = Path(td)
            _write_text(p_src / "error.rs", "pub struct Err;\n")
            _write_text(p_src / "hdr.rs", "use crate::error::Err;\npub fn tone() -> Err { Err }\n")
            _write_text(p_src / "session.rs", "use crate::hdr::tone;\npub fn run() { let _ = tone(); }\n")
            ok_player = cdc.check_rust_module_cycles(
                p_src,
                upper_modules=cdc.PLAYER_UPPER_MODULES,
                shared_modules=cdc.PLAYER_SHARED_MODULES,
            )
            self.assertEqual(ok_player.worst(), cdc.OK, ok_player.items)

            # ytb-player で下位共有層 error がドメイン層 hdr を参照すると ERROR
            _write_text(p_src / "error.rs", "use crate::hdr::tone;\npub fn bad() { let _ = tone(); }\n")
            bad_shared = cdc.check_rust_module_cycles(
                p_src,
                upper_modules=cdc.PLAYER_UPPER_MODULES,
                shared_modules=cdc.PLAYER_SHARED_MODULES,
            )
            self.assertEqual(bad_shared.worst(), cdc.ERROR)
            self.assertIn("下位共有層 `error` がドメイン層 `hdr`", "\n".join(m for _, m in bad_shared.items))

            # ytb-player でドメイン層 hdr が上位層 session を参照すると ERROR
            _write_text(p_src / "error.rs", "pub struct Err;\n")
            _write_text(p_src / "hdr.rs", "use crate::session::run;\npub fn tone() { run(); }\n")
            bad_upper = cdc.check_rust_module_cycles(
                p_src,
                upper_modules=cdc.PLAYER_UPPER_MODULES,
                shared_modules=cdc.PLAYER_SHARED_MODULES,
            )
            self.assertEqual(bad_upper.worst(), cdc.ERROR)
            self.assertIn("ドメイン層 `hdr` が上位層 `session`", "\n".join(m for _, m in bad_upper.items))

            # クレート間非依存境界: ytb-gpui -> ytb-player / ytb-player -> ytb-core を検出
            f_iso = rust_cycle_check.Findings([])
            bad_gpui_toml = p_src / "gpui_Cargo.toml"
            _write_text(bad_gpui_toml, '[dependencies]\nytb-player = { path = "../ytb-player" }\n')
            rust_cycle_check._check_crate_no_forbidden_deps(
                "ytb-gpui",
                bad_gpui_toml,
                p_src / "none.lock",
                rust_cycle_check._FORBIDDEN_GPUI_DEP_EXACT,
                (),
                f_iso,
            )
            self.assertEqual(f_iso.worst(), rust_cycle_check.ERROR)
            self.assertIn("ytb-player", "\n".join(m for _, m in f_iso.items))

        ok_cases: tuple[tuple[str, dict[str, str]], ...] = (
            (
                "self_ref_and_lower_layer",
                {
                    "db/mod.rs": "pub fn ok() {}\n",
                    "alpha/mod.rs": (
                        "mod sub;\nuse crate::alpha::sub::helper;\nuse crate::db::ok;\n"
                        "pub fn top() { helper(); ok(); }\n"
                    ),
                    "alpha/sub.rs": "use super::top;\npub fn helper() { crate::alpha::top(); }\n",
                },
            ),
            (
                "same_module_super_depth",
                {
                    "beta.rs": "use crate::alpha::A;\npub struct B;\n",
                    "alpha/mod.rs": "pub struct A;\nmod sub;\n",
                    "alpha/sub/deep.rs": "use super::helper;\nuse super::super::A;\n",
                },
            ),
            (
                "strings_and_char_literals",
                {
                    "beta.rs": "use crate::alpha::ok;\npub fn b() { ok(); }\n",
                    "alpha.rs": (
                        "pub fn ok() {\n"
                        "    let q = '\"';\n"
                        '    let s1 = "use crate::beta::b;";\n'
                        '    let s2 = r#"crate::beta::b()"#;\n'
                        '    let s3 = br##"super::beta::b()"##;\n'
                        "    let _ = (q, s1, s2, s3);\n"
                        "}\n"
                    ),
                },
            ),
            (
                "cfg_test_module_only",
                {
                    "beta.rs": "use crate::alpha::f;\n",
                    "alpha.rs": (
                        "#[cfg(test)]\n"
                        "mod tests {\n"
                        "    use crate::beta::g;\n"
                        "}\n"
                        "pub fn f() {}\n"
                    ),
                },
            ),
            (
                "tests_dir_excluded",
                {
                    "alpha.rs": "pub struct Y;\n",
                    "db/mod.rs": "pub fn d() {}\n",
                    "db/tests/foo.rs": "use crate::alpha::Y;\n",
                },
            ),
        )
        for case_name, files in ok_cases:
            with self.subTest(ok_case=case_name):
                self._assert_rust_cycles_ok(files)

        error_cases: tuple[tuple[str, dict[str, str], tuple[str, ...]], ...] = (
            (
                "two_node_cycle",
                {
                    "a.rs": "use crate::b::fb;\npub fn fa() { fb(); }\n",
                    "b.rs": "use crate::a::fa;\npub fn fb() { fa(); }\n",
                },
                ("a -> b -> a",),
            ),
            (
                "three_node_cycle",
                {
                    "a.rs": "pub fn f() { crate::b::f(); }\n",
                    "b.rs": "pub fn f() { crate::c::f(); }\n",
                    "c.rs": "pub fn f() { crate::a::f(); }\n",
                },
                ("a -> b -> c -> a",),
            ),
            *(
                (
                    f"shared_reverse_{shared_mod}_{domain_mod}",
                    {
                        f"{shared_mod}.rs": f"use crate::{domain_mod}::Item;\n",
                        f"{domain_mod}.rs": "pub struct Item;\n",
                    },
                    (f"下位共有層 `{shared_mod}`", f"ドメイン層 `{domain_mod}`"),
                )
                for shared_mod, domain_mod in (("db", "mpv"), ("model", "chat"), ("util", "yt"))
            ),
            (
                "nested_use_crate_braces",
                {
                    "beta.rs": "use crate::alpha::A;\npub struct B;\n",
                    "alpha/mod.rs": "pub struct A;\nmod sub;\n",
                    "alpha/sub/deep.rs": "use crate::{alpha::A, beta::{B as B2}};\n",
                },
                ("alpha -> beta -> alpha",),
            ),
            (
                "super_depth_3",
                {
                    "beta.rs": "use crate::alpha::A;\npub struct B;\n",
                    "alpha/mod.rs": "pub struct A;\nmod sub;\n",
                    "alpha/sub/deep.rs": "use super::super::super::beta::B;\n",
                },
                ("alpha -> beta -> alpha",),
            ),
            (
                "super_depth_1_root_file",
                {
                    "beta.rs": "use crate::alpha::A;\npub struct B;\n",
                    "alpha.rs": "use super::beta::B;\npub struct A;\n",
                },
                ("alpha -> beta -> alpha",),
            ),
            (
                "comment_cfg_test_not_stripped",
                {
                    "beta.rs": "use crate::alpha::f;\n",
                    "alpha.rs": (
                        "// #[cfg(test)]\n"
                        "/* #[cfg(test)] */\n"
                        "pub fn f() { crate::beta::g(); }\n"
                    ),
                },
                ("alpha -> beta -> alpha",),
            ),
            (
                "prod_code_after_cfg_test",
                {
                    "beta.rs": "use crate::alpha::f;\n",
                    "alpha.rs": (
                        "#[cfg(test)]\n"
                        "mod tests {\n"
                        "    use super::f;\n"
                        "}\n"
                        "pub fn f() { crate::beta::g(); }\n"
                    ),
                },
                ("alpha -> beta -> alpha",),
            ),
            (
                "nested_subdir_attribution",
                {
                    "beta.rs": "use crate::alpha::Y;\n",
                    "alpha/mod.rs": "pub struct Y;\n",
                    "alpha/nested/leaf.rs": "use crate::beta;\n",
                },
                ("alpha -> beta -> alpha",),
            ),
        )
        for case_name, files, expected in error_cases:
            with self.subTest(error_case=case_name):
                self._assert_rust_cycles_error(files, expected)

    def test_sc06_rust_cfg_field_and_node_stripping(self) -> None:
        beta_file = {"beta.rs": "use crate::alpha::f;\npub fn b() {}\n"}
        beta_struct_file = {"beta.rs": "use crate::alpha::S;\npub struct B;\n"}

        ok_cases: tuple[tuple[str, dict[str, str]], ...] = (
            (
                "struct_decl_and_literal_cfg_test_fields_only",
                {
                    **beta_struct_file,
                    "alpha.rs": (
                        "pub struct S {\n"
                        "    #[cfg(test)]\n"
                        "    map: std::collections::HashMap<String, crate::beta::B>,\n"
                        "    #[cfg(test)]\n"
                        "    tail: crate::beta::B\n"
                        "}\n"
                        "pub fn make() -> S {\n"
                        "    S {\n"
                        "        #[cfg(test)]\n"
                        "        map: Default::default(),\n"
                        "        #[cfg(test)]\n"
                        "        tail: crate::beta::B\n"
                        "    }\n"
                        "}\n"
                    ),
                },
            ),
            (
                "where_const_match_arm_cfg_test",
                {
                    **beta_file,
                    "alpha.rs": (
                        "#[cfg(test)]\n"
                        "fn helper<T, U>()\n"
                        "where\n"
                        "    T: Clone,\n"
                        "    U: Default,\n"
                        "{\n"
                        "    crate::beta::b();\n"
                        "}\n"
                        "#[cfg(test)]\n"
                        "const X: () = { let _ = 1; crate::beta::b() };\n"
                        "pub fn f(n: i32) {\n"
                        "    match n {\n"
                        "        #[cfg(test)]\n"
                        "        0 => { crate::beta::b(); }\n"
                        "        _ => {}\n"
                        "    }\n"
                        "}\n"
                    ),
                },
            ),
            (
                "brace_macro_expr_continuation",
                {
                    **beta_file,
                    "alpha.rs": (
                        "pub fn f(cond: bool, n: i32) -> Result<i32, ()> {\n"
                        "    #[cfg(test)]\n"
                        "    my_macro! { 1_i32 }.apply(crate::beta::b());\n"
                        "    #[cfg(test)]\n"
                        "    my_macro! { Ok::<i32, ()>(crate::beta::b()) }?;\n"
                        "    match n {\n"
                        "        #[cfg(test)]\n"
                        "        0 => my_macro! { 1 } + crate::beta::b(),\n"
                        "        #[cfg(test)]\n"
                        "        1 => { 1_i32 }.apply(crate::beta::b()),\n"
                        "        #[cfg(test)]\n"
                        "        2 => { Ok::<i32, ()>(crate::beta::b()) }?,\n"
                        "        #[cfg(test)]\n"
                        "        3 => if cond {\n"
                        "            let _ = 1;\n"
                        "        } else {\n"
                        "            crate::beta::b();\n"
                        "        }\n"
                        "        _ => {}\n"
                        "    }\n"
                        "    Ok(0)\n"
                        "}\n"
                    ),
                },
            ),
            (
                "brace_macro_pattern_guard_and_or",
                {
                    **beta_file,
                    "alpha.rs": (
                        "pub fn f(n: i32) {\n"
                        "    match n {\n"
                        "        #[cfg(test)]\n"
                        "        zero!{} if n == 0 => crate::beta::b(),\n"
                        "        #[cfg(test)]\n"
                        "        one!{}\n"
                        "        | 1 => crate::beta::b(),\n"
                        "        _ => {}\n"
                        "    }\n"
                        "}\n"
                    ),
                },
            ),
            (
                "or_pattern_struct_guard_and_or",
                {
                    **beta_file,
                    "alpha.rs": (
                        "pub enum Value { Zero, Other { x: i32 } }\n"
                        "pub fn f(v: Value, ready: bool) {\n"
                        "    match v {\n"
                        "        #[cfg(test)]\n"
                        "        zero!{} | Value::Other { .. } if ready => crate::beta::b(),\n"
                        "        #[cfg(test)]\n"
                        "        zero!{} | Value::Other { .. }\n"
                        "        | Value::Zero => crate::beta::b(),\n"
                        "        _ => {}\n"
                        "    }\n"
                        "}\n"
                    ),
                },
            ),
            (
                "if_cond_block_test_body",
                {
                    **beta_file,
                    "alpha.rs": (
                        "pub fn f(n: i32, cond: bool, opt: Option<i32>) {\n"
                        "    match n {\n"
                        "        #[cfg(test)]\n"
                        "        0 => if { cond } && true { crate::beta::b(); }\n"
                        "        #[cfg(test)]\n"
                        "        1 => if { cond } { crate::beta::b(); }\n"
                        "        #[cfg(test)]\n"
                        "        2 => if cond {} else if { opt }.is_some() { crate::beta::b(); } else {}\n"
                        "        _ => {}\n"
                        "    }\n"
                        "    #[cfg(test)]\n"
                        "    if { cond } { crate::beta::b(); }\n"
                        "}\n"
                    ),
                },
            ),
            (
                "extern_c_fn_test_only",
                {
                    **beta_file,
                    "alpha.rs": (
                        "#[cfg(test)]\n"
                        'extern "C" fn test_only() { crate::beta::b(); }\n'
                        "pub fn prod() {}\n"
                    ),
                },
            ),
            (
                "float_as_cast_unicode_ident_test_body",
                {
                    **beta_file,
                    "alpha.rs": (
                        "pub fn f(x: f64, p: *const u8) {\n"
                        "    #[cfg(test)]\n"
                        "    if x > 1. { crate::beta::b(); }\n"
                        "    #[cfg(test)]\n"
                        "    match p as *const Option<u8> { _ => crate::beta::b() }\n"
                        "    #[cfg(test)]\n"
                        "    let 準備 = true;\n"
                        "    #[cfg(test)]\n"
                        "    if 準備 { crate::beta::b(); };\n"
                        "    let 本番 = true;\n"
                        "    if 本番 { core::hint::black_box(()); }\n"
                        "}\n"
                    ),
                },
            ),
        )
        for case_name, files in ok_cases:
            with self.subTest(cfg_strip_ok=case_name):
                self._assert_rust_cycles_ok(files)

        error_cases: tuple[tuple[str, dict[str, str], str], ...] = (
            (
                "struct_decl_and_literal_prod_dep",
                {
                    "chat/mod.rs": "use crate::innertube::InnerTube;\npub struct PopupGeometry;\n",
                    "innertube/mod.rs": (
                        "pub struct InnerTube {\n"
                        "    client: i32,\n"
                        "    #[cfg(test)]\n"
                        "    ytcfg_url: String,\n"
                        "    #[cfg(test)]\n"
                        "    api_base: String,\n"
                        "}\n"
                        "impl InnerTube {\n"
                        "    pub fn new() -> Self {\n"
                        "        let _ = crate::chat::PopupGeometry;\n"
                        "        Self {\n"
                        "            client: 0,\n"
                        "            #[cfg(test)]\n"
                        "            ytcfg_url: String::new(),\n"
                        "            #[cfg(test)]\n"
                        "            api_base: String::new()\n"
                        "        }\n"
                        "    }\n"
                        "}\n"
                    ),
                },
                "chat -> innertube -> chat",
            ),
            (
                "struct_literal_no_trailing_comma_then_prod",
                {
                    **beta_struct_file,
                    "alpha.rs": (
                        "pub struct S {\n"
                        "    #[cfg(test)]\n"
                        "    tail: String\n"
                        "}\n"
                        "pub fn make() -> S {\n"
                        "    let _s = S {\n"
                        "        #[cfg(test)]\n"
                        "        tail: String::new()\n"
                        "    };\n"
                        "    let _ = crate::beta::B;\n"
                        "    _s\n"
                        "}\n"
                    ),
                },
                "alpha -> beta -> alpha",
            ),
            (
                "match_arm_prod_after_cfg_test",
                {
                    **beta_file,
                    "alpha.rs": (
                        "pub fn f(n: i32) {\n"
                        "    match n {\n"
                        "        #[cfg(test)]\n"
                        "        0 => { let _ = 1; }\n"
                        "        _ => crate::beta::b(),\n"
                        "    }\n"
                        "}\n"
                    ),
                },
                "alpha -> beta -> alpha",
            ),
            (
                "brace_macro_stmt_no_semi",
                {
                    **beta_file,
                    "alpha.rs": (
                        "pub fn f() {\n"
                        "    #[cfg(test)]\n"
                        "    assert! { true }\n"
                        "    crate::beta::b();\n"
                        "}\n"
                    ),
                },
                "alpha -> beta -> alpha",
            ),
            (
                "brace_macro_item_no_semi",
                {
                    **beta_file,
                    "alpha.rs": (
                        "#[cfg(test)]\n"
                        "std::assert! { true }\n"
                        "pub fn f() { crate::beta::b(); }\n"
                    ),
                },
                "alpha -> beta -> alpha",
            ),
            (
                "comma_omitted_ref_arm",
                {
                    **beta_file,
                    "alpha.rs": (
                        "pub fn f(x: &&i32) {\n"
                        "    match x {\n"
                        "        #[cfg(test)]\n"
                        "        &&0 => {}\n"
                        "        &&1 => { crate::beta::b(); }\n"
                        "        _ => {}\n"
                        "    }\n"
                        "}\n"
                    ),
                },
                "alpha -> beta -> alpha",
            ),
            (
                "comma_omitted_if_ref_arm",
                {
                    **beta_file,
                    "alpha.rs": (
                        "pub fn f(x: &&i32, cond: bool) {\n"
                        "    match x {\n"
                        "        #[cfg(test)]\n"
                        "        &&0 => if cond {} else {}\n"
                        "        &&1 => { crate::beta::b(); }\n"
                        "        _ => {}\n"
                        "    }\n"
                        "}\n"
                    ),
                },
                "alpha -> beta -> alpha",
            ),
            (
                "comma_omitted_range_arm",
                {
                    **beta_file,
                    "alpha.rs": (
                        "pub fn f(x: i32) {\n"
                        "    match x {\n"
                        "        #[cfg(test)]\n"
                        "        0 => {}\n"
                        "        ..=10 => { crate::beta::b(); }\n"
                        "        _ => {}\n"
                        "    }\n"
                        "}\n"
                    ),
                },
                "alpha -> beta -> alpha",
            ),
            (
                "brace_macro_pattern_guard_then_prod_arm",
                {
                    **beta_file,
                    "alpha.rs": (
                        "pub fn f(x: &&i32, cond: bool) {\n"
                        "    match x {\n"
                        "        #[cfg(test)]\n"
                        "        zero!{} if cond => { let _ = 1; }\n"
                        "        &&1 => { crate::beta::b(); }\n"
                        "        _ => {}\n"
                        "    }\n"
                        "}\n"
                    ),
                },
                "alpha -> beta -> alpha",
            ),
            (
                "brace_macro_stmt_then_if",
                {
                    **beta_file,
                    "alpha.rs": (
                        "pub fn f(cond: bool) {\n"
                        "    #[cfg(test)]\n"
                        "    assert! { true }\n"
                        "    if cond {\n"
                        "        crate::beta::b();\n"
                        "    }\n"
                        "}\n"
                    ),
                },
                "alpha -> beta -> alpha",
            ),
            (
                "if_cond_block_dot",
                {
                    **beta_file,
                    "alpha.rs": (
                        "pub fn f(n: i32, opt: Option<i32>, s: &str) {\n"
                        "    match n {\n"
                        "        #[cfg(test)]\n"
                        "        0 => if { opt }.is_some() {}\n"
                        "        1 => { crate::beta::b(); }\n"
                        "        _ => {}\n"
                        "    }\n"
                        "    let _ = s;\n"
                        "}\n"
                    ),
                },
                "alpha -> beta -> alpha",
            ),
            (
                "if_cond_str_eq",
                {
                    **beta_file,
                    "alpha.rs": (
                        "pub fn f(n: i32, s: &str) {\n"
                        "    match n {\n"
                        "        #[cfg(test)]\n"
                        '        0 => if s == "abc" {}\n'
                        "        1 => { crate::beta::b(); }\n"
                        "        _ => {}\n"
                        "    }\n"
                        "}\n"
                    ),
                },
                "alpha -> beta -> alpha",
            ),
            (
                "labeled_loop_then_prod",
                {
                    **beta_file,
                    "alpha.rs": (
                        "pub fn f() {\n"
                        "    #[cfg(test)]\n"
                        "    'a: loop { break 'a; }\n"
                        "    crate::beta::b();\n"
                        "}\n"
                    ),
                },
                "alpha -> beta -> alpha",
            ),
            (
                "extern_c_fn",
                {
                    **beta_file,
                    "alpha.rs": (
                        "#[cfg(test)]\n"
                        'extern "C" fn test_only() {}\n'
                        "pub fn prod() { crate::beta::b(); }\n"
                    ),
                },
                "alpha -> beta -> alpha",
            ),
            (
                "unsafe_extern_raw_abi_fn",
                {
                    **beta_file,
                    "alpha.rs": (
                        "#[cfg(test)]\n"
                        'pub unsafe extern r#"C"# fn test_raw_abi() {}\n'
                        "pub fn prod() { crate::beta::b(); }\n"
                    ),
                },
                "alpha -> beta -> alpha",
            ),
            (
                "extern_c_block",
                {
                    **beta_file,
                    "alpha.rs": (
                        "#[cfg(test)]\n"
                        'extern "C" { fn ext_test(); }\n'
                        "pub fn prod() { crate::beta::b(); }\n"
                    ),
                },
                "alpha -> beta -> alpha",
            ),
            (
                "trailing_dot_float",
                {
                    **beta_file,
                    "alpha.rs": (
                        "pub fn f(x: f64) {\n"
                        "    #[cfg(test)]\n"
                        "    if x > 1. {}\n"
                        "    crate::beta::b();\n"
                        "}\n"
                    ),
                },
                "alpha -> beta -> alpha",
            ),
            (
                "float_variants",
                {
                    **beta_file,
                    "alpha.rs": (
                        "pub fn f(x: f64) {\n"
                        "    #[cfg(test)]\n"
                        "    if x > 1_000. || x < 1.0e-5 {}\n"
                        "    crate::beta::b();\n"
                        "}\n"
                    ),
                },
                "alpha -> beta -> alpha",
            ),
            (
                "as_cast_generic_match",
                {
                    **beta_file,
                    "alpha.rs": (
                        "pub fn f(x: *const u8) {\n"
                        "    #[cfg(test)]\n"
                        "    match x as *const Option<u8> { _ => () }\n"
                        "    crate::beta::b();\n"
                        "}\n"
                    ),
                },
                "alpha -> beta -> alpha",
            ),
            (
                "as_cast_nested_generic_match",
                {
                    **beta_file,
                    "alpha.rs": (
                        "pub fn f(x: *const u8) {\n"
                        "    #[cfg(test)]\n"
                        "    match x as *const Option<Vec<u8>> { _ => () }\n"
                        "    crate::beta::b();\n"
                        "}\n"
                    ),
                },
                "alpha -> beta -> alpha",
            ),
            (
                "as_cast_generic_if_cmp",
                {
                    **beta_file,
                    "alpha.rs": (
                        "pub fn f(x: *const u8) {\n"
                        "    #[cfg(test)]\n"
                        "    if x as *const Option<u8> != core::ptr::null() {}\n"
                        "    crate::beta::b();\n"
                        "}\n"
                    ),
                },
                "alpha -> beta -> alpha",
            ),
            (
                "as_cast_fn_ptr_return_generic",
                {
                    **beta_file,
                    "alpha.rs": (
                        'pub fn f(g: unsafe extern "C" fn(*const Option<u8>) -> Option<u8>) {\n'
                        "    #[cfg(test)]\n"
                        '    match g as unsafe extern "C" fn(*const Option<u8>) -> Option<u8> { _ => () }\n'
                        "    crate::beta::b();\n"
                        "}\n"
                    ),
                },
                "alpha -> beta -> alpha",
            ),
            (
                "as_cast_generic_lt_followed_by_if_gt",
                {
                    **beta_file,
                    "alpha.rs": (
                        "pub fn f(x: *const Option<u8>, y: *const Option<u8>, z: i32) {\n"
                        "    #[cfg(test)]\n"
                        "    if x as *const Option<u8> < y {}\n"
                        "    if z > 0 { crate::beta::b(); }\n"
                        "}\n"
                    ),
                },
                "alpha -> beta -> alpha",
            ),
            (
                "as_cast_array_lt_followed_by_if_gt",
                {
                    **beta_file,
                    "alpha.rs": (
                        "pub fn f(x: *const [u8; 1], y: *const [u8; 1], z: i32) {\n"
                        "    #[cfg(test)]\n"
                        "    if x as *const [u8; 1] < y {}\n"
                        "    if z > 0 { crate::beta::b(); }\n"
                        "}\n"
                    ),
                },
                "alpha -> beta -> alpha",
            ),
            (
                "as_cast_fn_ptr_ret_generic_lt_followed_by_if_gt",
                {
                    **beta_file,
                    "alpha.rs": (
                        "pub fn f(x: fn(u8) -> Option<u8>, y: fn(u8) -> Option<u8>, z: i32) {\n"
                        "    #[cfg(test)]\n"
                        "    if x as fn(u8) -> Option<u8> < y {}\n"
                        "    if z > 0 { crate::beta::b(); }\n"
                        "}\n"
                    ),
                },
                "alpha -> beta -> alpha",
            ),
            (
                "unicode_ident_in_cfg_test_if",
                {
                    **beta_file,
                    "alpha.rs": (
                        "pub fn f() {\n"
                        "    #[cfg(test)]\n"
                        "    let 準備 = true;\n"
                        "    #[cfg(test)]\n"
                        "    if 準備 { core::hint::black_box(()); };\n"
                        "    crate::beta::b();\n"
                        "}\n"
                    ),
                },
                "alpha -> beta -> alpha",
            ),
        )
        for case_name, files, expected_cycle in error_cases:
            with self.subTest(cfg_strip_error=case_name):
                self._assert_rust_cycles_error(files, expected_cycle)

        # 制御構文ヘッダ終端が判定不能な場合でも後続の本番コードを黙って除外しない
        stripped_fallback = cdc._strip_cfg_test_items(
            "pub fn f() { #[cfg(test)] if unclosed_header; crate::beta::b(); }\n"
        )
        self.assertIn("crate::beta::b();", stripped_fallback)

    def test_sc06_rust_cfg_disjoint_os_cycle_is_conservative_error(self) -> None:
        # OS ごとの cfg が同時成立しなくても、CI は全対象 OS をまたぐ保守的な
        # 依存集合で循環を拒否する。プラットフォーム固有実装へ分割するときに
        # 循環設計を持ち込ませないための intentional な過検出である。
        self._assert_rust_cycles_error(
            {
                "alpha.rs": "#[cfg(windows)]\npub fn f() { crate::beta::b(); }\n",
                "beta.rs": "#[cfg(unix)]\npub fn b() { crate::alpha::f(); }\n",
            },
            "alpha -> beta -> alpha",
        )

    def test_sc06_rust_submodule_file_cycles(self) -> None:
        files = {
            "lib.rs": "pub mod mpv;\n",
            "mpv/mod.rs": "pub mod player; pub mod player_events;\n",
            "mpv/player.rs": "use super::player_events::event_pump;\n",
            "mpv/player_events.rs": "use super::player::MpvPlayer;\n",
        }
        self._assert_rust_cycles_error(
            files,
            "Rust サブモジュール循環依存: mpv/player -> mpv/player_events -> mpv/player",
        )

        acyclic = {
            "lib.rs": "pub mod mpv;\n",
            "mpv/mod.rs": "pub mod player; pub mod player_events; pub mod player_args;\n",
            "mpv/player.rs": "use super::player_args::SpawnOptions;\n",
            "mpv/player_args.rs": "pub struct SpawnOptions;\n",
            "mpv/player_events.rs": "use super::player_args::SpawnOptions;\n",
        }
        self._assert_rust_cycles_ok(acyclic)

        grouped = {
            "lib.rs": "pub mod mpv;\n",
            "mpv/mod.rs": "pub mod player; pub mod player_events; pub mod player_args;\n",
            "mpv/player.rs": "use super::{player_args::SpawnOptions, player_events::event_pump};\n",
            "mpv/player_args.rs": "pub struct SpawnOptions;\n",
            "mpv/player_events.rs": "use super::player::MpvPlayer;\n",
        }
        self._assert_rust_cycles_error(
            grouped,
            "Rust サブモジュール循環依存: mpv/player -> mpv/player_events -> mpv/player",
        )

        grouped_prefix_is_not_edge = {
            "lib.rs": "pub mod mpv;\n",
            "mpv/mod.rs": "pub mod player; pub mod events;\n",
            "mpv/player.rs": "mod imp { use super::super::events::{types::Event}; }\n",
            "mpv/events.rs": "use super::player::MpvPlayer; pub mod types;\n",
            "mpv/events/types.rs": "pub struct Event;\n",
        }
        self._assert_rust_cycles_ok(grouped_prefix_is_not_edge)

        inline_super = {
            "lib.rs": "pub mod mpv;\n",
            "mpv/mod.rs": "pub mod player; pub mod events;\n",
            "mpv/player.rs": "mod imp { use super::super::events::Event; }\n",
            "mpv/events.rs": "use super::player::MpvPlayer; pub struct Event;\n",
        }
        self._assert_rust_cycles_error(
            inline_super,
            "Rust サブモジュール循環依存: mpv/events -> mpv/player -> mpv/events",
        )

        inline_child_only = {
            "lib.rs": "pub mod mpv;\n",
            "mpv/mod.rs": "pub mod player;\n",
            "mpv/player.rs": "mod events { pub struct Event; } mod imp { use super::events::Event; }\n",
        }
        self._assert_rust_cycles_ok(inline_child_only)

        # 親モジュールの再エクスポートと子から親への型・定数参照は、Rust の
        # モジュール階層として許容する。禁止対象は兄弟サブモジュール間などの
        # 横方向の循環であり、親子の名前空間構造そのものではない。
        parent_child = {
            "lib.rs": "pub mod mpv;\n",
            "mpv/mod.rs": "pub mod player;\npub use player::open;\npub fn config() {}\n",
            "mpv/player.rs": "use super::config;\npub fn open() { config(); }\n",
        }
        self._assert_rust_cycles_ok(parent_child)

        root_fn_same_name = {
            "lib.rs": "pub mod error; pub mod commands; pub fn error() {}\n",
            "commands.rs": "pub fn cmd() { crate::error(); }\n",
            "error.rs": "pub fn helper() { crate::commands::cmd(); }\n",
        }
        self._assert_rust_cycles_ok(root_fn_same_name)

        root_module_path_cycle = {
            "lib.rs": "pub mod error; pub mod commands; pub fn error() {}\n",
            "commands.rs": "pub fn cmd() { crate::error::helper(); }\n",
            "error.rs": "pub fn helper() { crate::commands::cmd(); }\n",
        }
        self._assert_rust_cycles_error(
            root_module_path_cycle,
            "commands -> error -> commands",
        )

    def test_sc06_rust_inline_mod_super_depth(self) -> None:
        base_files = {
            "chat/mod.rs": "use crate::mpv::ipc;\npub mod popup { pub struct PopupGeometry; pub fn f() {} }\n",
            "mpv/mod.rs": "pub mod ipc;\n",
        }
        error_cases: tuple[tuple[str, str], ...] = (
            (
                "inline_mod_use_super3",
                "#[cfg(unix)]\nmod imp {\n    use super::super::super::chat::popup::PopupGeometry as _;\n}\n",
            ),
            (
                "inline_mod_multiline_direct_super3",
                "#[cfg(unix)]\nmod\n    imp\n{\n    pub fn run() {\n        super::super::super::chat::popup::f();\n    }\n}\n",
            ),
            (
                "two_level_nested_inline_mod_super4",
                "mod outer {\n    mod inner {\n        pub fn run() {\n            super::super::super::super::chat::popup::f();\n        }\n    }\n}\n",
            ),
        )
        for case_name, ipc_code in error_cases:
            with self.subTest(inline_mod_error=case_name):
                self._assert_rust_cycles_error(
                    {**base_files, "mpv/ipc.rs": ipc_code},
                    "chat -> mpv -> chat",
                )

        # クレート直下に届かない super::super::helper は誤検知しない
        self._assert_rust_cycles_ok(
            {**base_files, "mpv/ipc.rs": "mod imp {\n    use super::super::helper;\n}\n"}
        )

    def test_sc06_rust_cfg_boolean_expressions(self) -> None:
        # 3 値論理の直接検証（test = false 時の評価）
        eval_cases: tuple[tuple[str, bool | None], ...] = (
            ("test", False),
            ("all(test, unix)", False),
            ("all(test, windows)", False),
            ('all(test, target_os = "linux")', False),
            ("any(all(test, unix), all(test, windows))", False),
            ("not(not(test))", False),
            ("any(test, unix)", None),
            ("not(test)", True),
            ("not(all(test, unix))", True),
            ("all(unix, not(test))", None),
            ("unix", None),
        )
        for expr, expected in eval_cases:
            with self.subTest(cfg_expr=expr):
                self.assertIs(cdc._eval_cfg_non_test(expr), expected)

        base_files = {
            "chat/mod.rs": "use crate::mpv::ipc;\npub mod popup { pub struct PopupGeometry; }\n",
            "mpv/mod.rs": "pub mod ipc;\n",
        }
        self._assert_rust_cycles_ok(
            {
                **base_files,
                "mpv/ipc.rs": (
                    "#[cfg(all(test, unix))]\n"
                    "mod unix_tests {\n"
                    "    use crate::chat::popup::PopupGeometry as _;\n"
                    "}\n"
                    "#[cfg(all(test, windows))]\n"
                    "mod win_tests {\n"
                    "    use crate::chat::popup::PopupGeometry as _;\n"
                    "}\n"
                    '#[cfg(all(test, target_os = "linux"))]\n'
                    "mod linux_tests {\n"
                    "    use crate::chat::popup::PopupGeometry as _;\n"
                    "}\n"
                ),
            }
        )
        for case_name, ipc_code in (
            (
                "any_test_unix",
                "#[cfg(any(test, unix))]\nmod unix_or_test {\n    use crate::chat::popup::PopupGeometry as _;\n}\n",
            ),
            (
                "not_test",
                "#[cfg(not(test))]\nfn prod_only() {\n    let _ = crate::chat::popup::PopupGeometry;\n}\n",
            ),
        ):
            with self.subTest(cfg_prod_error=case_name):
                self._assert_rust_cycles_error(
                    {**base_files, "mpv/ipc.rs": ipc_code},
                    "chat -> mpv -> chat",
                )

    def test_sc06_rust_upper_layer_reverse_refs(self) -> None:
        # 1. ドメイン層・下位共有層から上位層への逆参照
        for upper_mod in ("error", "commands", "lib", "main"):
            with self.subTest(src_layer="domain", upper=upper_mod):
                self._assert_rust_cycles_error(
                    {
                        "error.rs": "pub struct UiError;\n",
                        "commands/mod.rs": "use crate::error::UiError;\npub fn cmd() -> UiError { UiError }\n",
                        "filter/mod.rs": f"use crate::{upper_mod}::Item;\n",
                    },
                    ("ドメイン層 `filter`", f"上位層 `{upper_mod}`"),
                )

        for shared_mod in ("db", "model", "util"):
            with self.subTest(src_layer="shared", shared=shared_mod):
                self._assert_rust_cycles_error(
                    {
                        "error.rs": "pub struct UiError;\n",
                        f"{shared_mod}.rs": "use super::error::UiError;\n",
                    },
                    (f"下位共有層 `{shared_mod}`", "上位層 `error`"),
                )

        # 2. 上位層→下位層・非循環な一方向ドメイン間参照は OK
        self._assert_rust_cycles_ok(
            {
                "lib.rs": (
                    "mod commands;\nmod error;\nmod db;\nmod util;\nmod innertube;\nmod chat;\n"
                    "pub fn run() { commands::cmd(); }\n"
                ),
                "error.rs": "use crate::db::Db;\npub struct UiError(Db);\n",
                "db.rs": "pub struct Db;\n",
                "util.rs": (
                    "#[cfg(windows)]\npub(crate) const CREATE_NO_WINDOW: u32 = 0x0800_0000;\n"
                    "#[macro_export]\nmacro_rules! my_util_mac { () => {}; }\n"
                ),
                "innertube.rs": (
                    "use crate::db::Db;\nuse std::path::Path;\n"
                    "pub struct InnerTube(Db);\n"
                    'pub fn f() { crate::my_util_mac!(); let _ = (crate::util::CREATE_NO_WINDOW, Path::new(".")); }\n'
                ),
                "chat.rs": "use crate::innertube::InnerTube;\npub struct Chat(InnerTube);\n",
                "commands/mod.rs": (
                    "use crate::chat::Chat;\nuse crate::db::Db;\nuse crate::error::UiError;\n"
                    "pub fn cmd() -> (Chat, Db, UiError) { todo!() }\n"
                ),
            }
        )

        # 3. lib.rs 直下項目への逆参照・上位層内循環
        upper_and_root_errors: tuple[tuple[str, dict[str, str], tuple[str, ...]], ...] = (
            (
                "lib_root_items_reverse",
                {
                    "lib.rs": (
                        "mod mpv;\nmod util;\n"
                        "#[cfg(windows)]\npub(crate) const CREATE_NO_WINDOW: u32 = 0x0800_0000;\n"
                        "pub(crate) fn root_helper() {}\n"
                    ),
                    "mpv/spawn.rs": "pub fn launch() { let _ = crate::CREATE_NO_WINDOW; }\n",
                    "util.rs": "pub fn f() { super::root_helper(); }\n",
                },
                (
                    "ドメイン層 `mpv` が上位層 `lib` を逆参照",
                    "下位共有層 `util` が上位層 `lib` を逆参照",
                ),
            ),
            (
                "commands_error_cycle",
                {
                    "commands/mod.rs": "use crate::error::UiError;\npub fn cmd() -> UiError { UiError }\n",
                    "error.rs": "use crate::commands::cmd;\npub struct UiError;\npub fn f() { let _ = cmd(); }\n",
                },
                ("commands -> error -> commands",),
            ),
            (
                "commands_lib_cycle",
                {
                    "lib.rs": "mod commands;\npub(crate) const ROOT_FLAG: bool = true;\npub fn run() { commands::cmd(); }\n",
                    "commands/mod.rs": "pub fn cmd() { let _ = crate::ROOT_FLAG; }\n",
                },
                ("commands -> lib -> commands",),
            ),
            (
                "same_name_upper_mod_and_root_fn",
                {
                    "lib.rs": "mod commands;\npub(crate) fn commands() {}\npub fn run() { commands::cmd(); }\n",
                    "commands/mod.rs": "pub fn cmd() { crate::commands(); }\n",
                },
                ("commands -> lib -> commands",),
            ),
        )
        for case_name, files, expected in upper_and_root_errors:
            with self.subTest(upper_root_error=case_name):
                self._assert_rust_cycles_error(files, expected)

        # 4. モジュールと同名の lib.rs 直下関数（mod feed; + fn feed()）
        same_name_base = {
            "lib.rs": "mod feed;\nmod chat;\npub(crate) fn feed() {}\n",
            "feed.rs": "pub fn poll() {}\n",
        }
        for case_name, chat_code in (
            ("crate_call", "pub fn f() { crate::feed(); }\n"),
            ("crate_turbofish", "pub fn f() { crate::feed::<i32>(); }\n"),
            ("super_call", "pub fn f() { super::feed(); }\n"),
            ("bare_use", "use crate::feed;\npub fn f() { feed(); }\n"),
        ):
            with self.subTest(same_name_root=case_name):
                self._assert_rust_cycles_error(
                    {**same_name_base, "chat.rs": chat_code},
                    "ドメイン層 `chat` が上位層 `lib` を逆参照",
                )

        for case_name, chat_code in (
            ("qualified_call", "pub fn f() { crate::feed::poll(); }\n"),
            ("qualified_use", "use crate::feed::poll;\npub fn f() { poll(); }\n"),
            ("use_self_group", "use crate::feed::{self};\npub fn f() { feed::poll(); }\n"),
            ("use_self_alias", "use crate::feed::{self as f};\npub fn run() { f::poll(); }\n"),
        ):
            with self.subTest(same_name_mod_only=case_name):
                self._assert_rust_cycles_ok({**same_name_base, "chat.rs": chat_code})

        self._assert_rust_cycles_ok(
            {
                **same_name_base,
                "feed.rs": "mod inner { pub(in crate::feed) fn poll() {} }\npub fn run() { inner::poll(); }\n",
                "chat.rs": "pub fn f() { crate::feed::run(); }\n",
            }
        )

        # 5. 未公開 macro_rules! と #[macro_export] / #[cfg_attr(..., macro_export)]
        macro_ok_cases: tuple[tuple[str, dict[str, str]], ...] = (
            (
                "private_macro_rules",
                {
                    "lib.rs": (
                        "mod feed;\nmod chat;\n"
                        "#[macro_export]\n#[cfg(test)]\nmacro_rules! test_only { () => {}; }\n"
                        "macro_rules! feed { () => {}; }\n"
                    ),
                    "feed.rs": "pub fn poll() {}\n",
                    "chat.rs": "use crate::feed;\npub fn run() { feed::poll(); }\n",
                },
            ),
            (
                "macro_export_with_use_self_only",
                {
                    "lib.rs": "mod feed;\nmod chat;\n#[macro_export]\nmacro_rules! feed { () => {}; }\n",
                    "feed.rs": "pub fn poll() {}\n",
                    "chat.rs": "use crate::feed::{self};\npub fn run() { feed::poll(); }\n",
                },
            ),
            *(
                (
                    case_name,
                    {
                        "lib.rs": f"mod feed;\nmod chat;\n{attr}\nmacro_rules! feed {{ () => {{}}; }}\n",
                        "feed.rs": "pub fn poll() {}\n",
                        "chat.rs": "use crate::feed;\npub fn run() { feed::poll(); }\n",
                    },
                )
                for case_name, attr in (
                    ("cfg_attr_test_only", "#[cfg_attr(test, macro_export)]"),
                    ("cfg_attr_all_test_unix", "#[cfg_attr(all(test, unix), macro_export)]"),
                    ("cfg_attr_nested_test", "#[cfg_attr(unix, cfg_attr(test, macro_export))]"),
                )
            ),
            *(
                (
                    case_name,
                    {
                        "lib.rs": f"mod feed;\nmod chat;\n{lib_attr}\nmacro_rules! feed {{ () => {{}}; }}\n",
                        "feed.rs": "pub fn poll() {}\n",
                        "chat.rs": chat_code,
                    },
                )
                for case_name, lib_attr, chat_code in (
                    (
                        "unix_macro_vs_windows_use",
                        "#[cfg_attr(unix, macro_export)]",
                        "#[cfg(windows)]\nuse crate::feed;\n#[cfg(windows)]\npub fn run() { feed::poll(); }\n",
                    ),
                    (
                        "unix_macro_vs_windows_fn_block",
                        "#[cfg_attr(unix, macro_export)]",
                        "#[cfg(windows)]\npub fn run() { use crate::feed; feed::poll(); }\n",
                    ),
                    (
                        "unix_macro_vs_inner_cfg_windows",
                        "#[cfg_attr(unix, macro_export)]",
                        "#![cfg(windows)]\nuse crate::feed;\npub fn run() { feed::poll(); }\n",
                    ),
                    (
                        "linux_macro_vs_windows_target_os",
                        '#[cfg_attr(target_os = "linux", macro_export)]',
                        '#[cfg(target_os = "windows")]\nuse crate::feed;\n',
                    ),
                    (
                        "cfg_unix_and_macro_export_vs_windows",
                        "#[cfg(unix)]\n#[macro_export]",
                        "#[cfg(windows)]\nuse crate::feed;\n",
                    ),
                    (
                        "feature_macro_vs_not_feature",
                        '#[cfg_attr(all(not(test), feature = "x"), macro_export)]',
                        '#[cfg(not(feature = "x"))]\nuse crate::feed;\n',
                    ),
                )
            ),
        )
        for case_name, files in macro_ok_cases:
            with self.subTest(macro_ok=case_name):
                self._assert_rust_cycles_ok(files)

        macro_error_cases: tuple[tuple[str, dict[str, str], str], ...] = (
            (
                "macro_export_bare_use",
                {
                    "lib.rs": "mod feed;\nmod chat;\n#[macro_export]\nmacro_rules! feed { () => {}; }\n",
                    "feed.rs": "pub fn poll() {}\n",
                    "chat.rs": "use crate::feed;\npub fn run() { feed::poll(); }\n",
                },
                "ドメイン層 `chat` が上位層 `lib` を逆参照",
            ),
            (
                "macro_export_invocation",
                {
                    "lib.rs": "mod feed;\nmod chat;\n#[macro_export]\nmacro_rules! feed { () => {}; }\n",
                    "feed.rs": "pub fn poll() {}\n",
                    "chat.rs": "pub fn run() { crate::feed!(); }\n",
                },
                "ドメイン層 `chat` が上位層 `lib` を逆参照",
            ),
            *(
                (
                    case_name,
                    {
                        "lib.rs": f"mod feed;\nmod chat;\n{attr}\nmacro_rules! root_helper {{ () => {{}}; }}\n",
                        "feed.rs": "#[cfg(unix)]\npub fn call_unix() { crate::root_helper!(); }\n",
                        "chat.rs": "pub fn noop() {}\n",
                    },
                    "ドメイン層 `feed` が上位層 `lib` を逆参照",
                )
                for case_name, attr in (
                    ("cfg_attr_unix", "#[cfg_attr(unix, macro_export)]"),
                    ("cfg_attr_multi_args", "#[cfg_attr(unix, allow(unused), macro_export(local_inner_macros))]"),
                    ("cfg_attr_nested_non_test", "#[cfg_attr(unix, cfg_attr(not(test), macro_export))]"),
                    ("cfg_attr_any_test_unix", "#[cfg_attr(any(test, unix), macro_export)]"),
                )
            ),
            *(
                (
                    case_name,
                    {
                        "lib.rs": f"mod feed;\nmod chat;\n{lib_attr}\nmacro_rules! feed {{ () => {{}}; }}\n",
                        "feed.rs": "pub fn poll() {}\n",
                        "chat.rs": chat_code,
                    },
                    "ドメイン層 `chat` が上位層 `lib` を逆参照",
                )
                for case_name, lib_attr, chat_code in (
                    (
                        "unix_macro_vs_unix_call",
                        "#[cfg_attr(unix, macro_export)]",
                        "#[cfg(unix)]\npub fn run() { crate::feed!(); }\n",
                    ),
                    (
                        "any_unix_windows_macro_vs_windows_use",
                        "#[cfg_attr(any(unix, windows), macro_export)]",
                        "#[cfg(windows)]\nuse crate::feed;\n",
                    ),
                )
            ),
        )
        for case_name, files, expected_msg in macro_error_cases:
            with self.subTest(macro_error=case_name):
                self._assert_rust_cycles_error(files, expected_msg)

        # 6. lib.rs 直下の extern fn / extern block / const
        lib_extern_base = (
            "mod feed;\n"
            'pub extern "C" fn helper() {}\n'
            'pub extern r#"C"# fn raw_helper() {}\n'
            'unsafe extern "C" {\n'
            "    pub fn foreign_helper();\n"
            "    pub safe fn safe_foreign_helper();\n"
            "    pub safe static SAFE_FOREIGN_VAL: i32;\n"
            "}\n"
            "pub const safe: i32 = 1;\n"
        )
        for case_name, feed_code in (
            ("extern_c_fn", "pub fn run() { crate::helper(); }\n"),
            ("extern_raw_abi_fn", "pub fn run() { crate::raw_helper(); }\n"),
            ("extern_c_block_fn", "pub fn run() { unsafe { crate::foreign_helper(); } }\n"),
            ("extern_c_block_safe_fn", "pub fn run() { crate::safe_foreign_helper(); }\n"),
            ("extern_c_block_safe_static", "pub fn run() -> i32 { crate::SAFE_FOREIGN_VAL }\n"),
            ("const_named_safe", "pub fn run() -> i32 { crate::safe }\n"),
        ):
            with self.subTest(lib_extern_root=case_name):
                self._assert_rust_cycles_error(
                    {"lib.rs": lib_extern_base, "feed.rs": feed_code},
                    "ドメイン層 `feed` が上位層 `lib` を逆参照",
                )

        # 7. 関数内別名（シャドウイング）と非シャドウイング
        alias_commands = {"commands/mod.rs": "pub fn cmd() { crate::root_helper(); }\n"}
        self._assert_rust_cycles_ok(
            {
                **alias_commands,
                "lib.rs": (
                    "mod commands;\n"
                    "pub(crate) fn root_helper() {}\n"
                    "pub fn run() {\n"
                    "    use std::mem as commands;\n"
                    "    commands::drop(1);\n"
                    "}\n"
                    "pub fn run_self_alias() {\n"
                    "    use std::mem::{self as commands};\n"
                    "    use commands::drop;\n"
                    "    drop(1);\n"
                    "}\n"
                    "pub fn run_after() {\n"
                    "    commands::drop(1);\n"
                    "    use std::mem as commands;\n"
                    "}\n"
                    "pub fn run_local_struct() {\n"
                    "    struct commands;\n"
                    "    impl commands { fn drop(_: i32) {} }\n"
                    "    commands::drop(1);\n"
                    "}\n"
                ),
            }
        )

        alias_error_cases: tuple[tuple[str, str], ...] = (
            (
                "after_scope",
                (
                    "mod commands;\n"
                    "pub(crate) fn root_helper() {}\n"
                    "pub fn run() {\n"
                    "    { use std::mem as commands; commands::drop(1); }\n"
                    "    commands::cmd();\n"
                    "}\n"
                ),
            ),
            (
                "explicit_crate",
                (
                    "mod commands;\n"
                    "pub(crate) fn root_helper() {}\n"
                    "pub fn run() {\n"
                    "    use std::mem as commands;\n"
                    "    commands::drop(1);\n"
                    "    crate::commands::cmd();\n"
                    "}\n"
                ),
            ),
            (
                "value_fn_alias",
                (
                    "mod commands;\n"
                    "pub(crate) fn root_helper() {}\n"
                    "pub fn run() {\n"
                    "    use std::mem::drop as commands;\n"
                    "    commands(1);\n"
                    "    commands::cmd();\n"
                    "}\n"
                ),
            ),
            (
                "prelude_value_alias",
                (
                    "mod commands;\n"
                    "pub(crate) fn root_helper() {}\n"
                    "pub fn run() {\n"
                    "    use drop as commands;\n"
                    "    commands(1);\n"
                    "    commands::cmd();\n"
                    "}\n"
                ),
            ),
            (
                "impl_assoc_type",
                (
                    "mod commands;\n"
                    "pub(crate) fn root_helper() {}\n"
                    "pub struct S;\n"
                    "pub trait T { type commands; fn f(); }\n"
                    "impl T for S {\n"
                    "    type commands = i32;\n"
                    "    fn f() { commands::cmd(); }\n"
                    "}\n"
                ),
            ),
        )
        for case_name, lib_code in alias_error_cases:
            with self.subTest(alias_error=case_name):
                self._assert_rust_cycles_error(
                    {**alias_commands, "lib.rs": lib_code},
                    "commands -> lib -> commands",
                )

if __name__ == "__main__":
    unittest.main()
