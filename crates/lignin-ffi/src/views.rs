//! Owned typed views over the same immutable subtrees as the generic AST handle.
use crate::AstNodeHandle;
pub use lignin_std::SyntaxError;
use lignin_std::{AstNode, StaticSyntaxLanguage};
use lignin_syntax::{SyntaxNode, SyntaxToken};

pub use lignin_lang_agda::{ast as agda, lignin_agda_schema};
pub use lignin_lang_bash::{ast as bash, lignin_bash_schema};
pub use lignin_lang_c::{ast as c, lignin_c_schema};
pub use lignin_lang_cpp::{ast as cpp, lignin_cpp_schema};
pub use lignin_lang_csharp::{ast as csharp, lignin_csharp_schema};
pub use lignin_lang_css::{ast as css, lignin_css_schema};
pub use lignin_lang_embedded_template::{
    ast as embedded_template, lignin_embedded_template_schema,
};
pub use lignin_lang_fluent::{ast as fluent, lignin_fluent_schema};
pub use lignin_lang_go::{ast as go, lignin_go_schema};
pub use lignin_lang_haskell::{ast as haskell, lignin_haskell_schema};
pub use lignin_lang_html::{ast as html, lignin_html_schema};
pub use lignin_lang_java::{ast as java, lignin_java_schema};
pub use lignin_lang_javascript::{ast as javascript, lignin_javascript_schema};
pub use lignin_lang_jsdoc::{ast as jsdoc, lignin_jsdoc_schema};
pub use lignin_lang_json::{ast as json, lignin_json_schema};
pub use lignin_lang_julia::{ast as julia, lignin_julia_schema};
pub use lignin_lang_lig::{ast as lig, lignin_lig_schema};
pub use lignin_lang_ocaml::{ast as ocaml, lignin_ocaml_schema};
pub use lignin_lang_php::{ast as php, lignin_php_schema};
pub use lignin_lang_python::{ast as python, lignin_python_schema};
pub use lignin_lang_ql::{ast as ql, lignin_ql_schema};
pub use lignin_lang_ql_dbscheme::{ast as ql_dbscheme, lignin_ql_dbscheme_schema};
pub use lignin_lang_regex::{ast as regex, lignin_regex_schema};
pub use lignin_lang_ruby::{ast as ruby, lignin_ruby_schema};
pub use lignin_lang_rust::{ast as rust, lignin_rust_schema};
pub use lignin_lang_scala::{ast as scala, lignin_scala_schema};
pub use lignin_lang_tsx::{ast as tsx, lignin_tsx_schema};
pub use lignin_lang_typescript::{ast as typescript, lignin_typescript_schema};
pub use lignin_lang_verilog::{ast as verilog, lignin_verilog_schema};

pub struct TypedNode<T: AstNode> {
    pub ast: T,
    root: AstNodeHandle,
}

impl<T: AstNode> TypedNode<T> {
    pub fn cast(root: &AstNodeHandle) -> Result<Self, String> {
        if root.syntax.digest() != T::Lang::PARSER.digest {
            return Err("node belongs to a different grammar".into());
        }
        let ast = T::cast(SyntaxNode::new_root(root.green.clone()))
            .ok_or_else(|| format!("unexpected node kind {}", root.kind()))?;
        Ok(Self {
            ast,
            root: root.clone(),
        })
    }
    pub fn node(&self) -> AstNodeHandle {
        let syntax = self.ast.syntax();
        AstNodeHandle {
            green: syntax.green().clone(),
            offset: self.root.offset + syntax.text_range().start.0,
            syntax: self.root.syntax.clone(),
            facts: self.root.facts.clone(),
        }
    }
    pub fn child<C: AstNode<Lang = T::Lang>>(&self, ast: C) -> TypedNode<C> {
        TypedNode {
            ast,
            root: self.root.clone(),
        }
    }
    pub fn token(&self, token: SyntaxToken) -> String {
        token
            .text(|kind| self.root.syntax.static_token_text(kind))
            .to_owned()
    }
}

#[macro_export]
macro_rules! export_views{
    ($emit:ident $options:tt)=>{
        $crate::views::lignin_python_schema!($emit $options);
        $crate::views::lignin_go_schema!($emit $options);
        $crate::views::lignin_json_schema!($emit $options);
        $crate::views::lignin_javascript_schema!($emit $options);
        $crate::views::lignin_java_schema!($emit $options);
        $crate::views::lignin_html_schema!($emit $options);
        $crate::views::lignin_css_schema!($emit $options);
        $crate::views::lignin_rust_schema!($emit $options);
        $crate::views::lignin_typescript_schema!($emit $options);
        $crate::views::lignin_tsx_schema!($emit $options);
        $crate::views::lignin_c_schema!($emit $options);
        $crate::views::lignin_cpp_schema!($emit $options);
        $crate::views::lignin_csharp_schema!($emit $options);
        $crate::views::lignin_bash_schema!($emit $options);
        $crate::views::lignin_ruby_schema!($emit $options);
        $crate::views::lignin_php_schema!($emit $options);
        $crate::views::lignin_julia_schema!($emit $options);
        $crate::views::lignin_regex_schema!($emit $options);
        $crate::views::lignin_jsdoc_schema!($emit $options);
        $crate::views::lignin_embedded_template_schema!($emit $options);
        $crate::views::lignin_ql_schema!($emit $options);
        $crate::views::lignin_ql_dbscheme_schema!($emit $options);
        $crate::views::lignin_ocaml_schema!($emit $options);
        $crate::views::lignin_scala_schema!($emit $options);
        $crate::views::lignin_haskell_schema!($emit $options);
        $crate::views::lignin_verilog_schema!($emit $options);
        $crate::views::lignin_agda_schema!($emit $options);
        $crate::views::lignin_fluent_schema!($emit $options);
        $crate::views::lignin_lig_schema!($emit $options);
    };
}

#[macro_export]
macro_rules! bind_views{
    ([$object:meta,$methods:meta,$factory:meta,$method:meta,$err:ty,$error:path] $lang:ident {
        $($class:ident $rust:ident
            [$($text:ident)*] [$($opt_text:ident)*]
            [$($child:ident $ty:ident)*] [$($opt:ident $optional:ident)*]
            [$($list:ident $item:ident)*]
        )*
    })=>{
        $(
            #[$object]
            pub struct $class {inner:$crate::views::TypedNode<$crate::views::$lang::$rust>}
            #[$methods]
            impl $class {
                #[$factory]
                pub fn cast(node:&AstNodeHandle)->Result<$class,$err>{
                    $crate::views::TypedNode::cast(&node.inner).map(|inner|Self{inner}).map_err($error)
                }
                #[$method]
                pub fn node(&self)->AstNodeHandle{AstNodeHandle{inner:self.inner.node()}}
                $(
                    #[$method]
                    pub fn $text(&self)->Result<String,$err>{
                        self.inner.ast.$text().map(|t|self.inner.token(t)).map_err(|e|$error(e.to_string()))
                    }
                )*
                $(
                    #[$method]
                    pub fn $opt_text(&self)->Option<String>{
                        self.inner.ast.$opt_text().map(|t|self.inner.token(t))
                    }
                )*
                $(
                    #[$method]
                    pub fn $child(&self)->Result<$ty,$err>{
                        self.inner.ast.$child().map(|child|$ty{inner:self.inner.child(child)}).map_err(|e|$error(e.to_string()))
                    }
                )*
                $(
                    #[$method]
                    pub fn $opt(&self)->Option<$optional>{
                        self.inner.ast.$opt().map(|child|$optional{inner:self.inner.child(child)})
                    }
                )*
                $(
                    #[$method]
                    pub fn $list(&self)->Result<Vec<$item>,$err>{
                        self.inner.ast.$list().map(|entry|entry.map(|child|$item{inner:self.inner.child(child)}).map_err(|e|$error(e.to_string()))).collect()
                    }
                )*
            }
        )*
    };
}
