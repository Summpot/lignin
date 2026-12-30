use lignin_syntax::{SyntaxNode, SyntaxToken};

use crate::{
    HighlightKind::{self, *},
    Highlighter,
};

impl Highlighter {
    fn is_callee(&self, node: &SyntaxNode) -> bool {
        let Some(parent) = node.parent() else {
            return false;
        };
        self.node_name(&parent) == "CallExpr"
            && node
                .parent_slot_index()
                .and_then(|i| self.field(parent.kind(), i))
                == Some("lhs")
    }

    pub(super) fn classify(&self, token: &SyntaxToken, kind: &str) -> Option<HighlightKind> {
        let node = token.parent();
        let parent = self.node_name(node);
        let field = self.field(node.kind(), token.parent_slot_index());
        // Generated lists and optional sequences may interpose anonymous
        // containers, e.g. between the second part of UI.Card and JsxName.
        let ancestor = |depth: usize| {
            std::iter::successors(node.parent(), SyntaxNode::parent)
                .filter(|n| !self.node_name(n).is_empty())
                .nth(depth - 1)
        };
        let outer = |depth| ancestor(depth).as_ref().map_or("", |n| self.node_name(n));
        let member = |depth| {
            if ancestor(depth).is_some_and(|expr| self.is_callee(&expr)) {
                Method
            } else {
                Property
            }
        };

        match self.language {
            "regex" => {
                return Some(match kind {
                    "IDENT" => Variable,
                    "COUNT" => Number,
                    "CHARACTER" | "ClassLiteral" => String,
                    "ESCAPE" | "EscapedChar" | "ClassEscape" | "PROPERTY" | "POSIX" | "BACKREF"
                    | "BOUNDARY" => Regexp,
                    "LPAREN" | "RPAREN" | "LBRACK" | "RBRACK" => Punctuation,
                    _ => Operator,
                });
            }
            "jsdoc" => {
                return Some(match kind {
                    "ParamTagName" | "NamedTagName" | "TypeTagName" | "AtName" | "InlineOpen" => {
                        Keyword
                    }
                    "TypeText" => Type,
                    "CodeText" | "STRING" => String,
                    "IDENT" if parent == "Name" => Parameter,
                    "IDENT" if parent == "Property" => Property,
                    "NUMBER" => Number,
                    _ => Comment,
                });
            }
            "embedded_template" => {
                return match kind {
                    "TEXT" => None,
                    "CODE" if parent == "Comment" || outer(1) == "Comment" => Some(Comment),
                    "CODE" => Some(String),
                    _ => Some(Keyword),
                };
            }
            "bash" => match kind {
                "HASH" | "CommentText" => return Some(Comment),
                "VAR" | "QVar" | "PVar" | "AVar" | "ParamName" | "AName" => return Some(Variable),
                "IDENT" | "WORD"
                    if matches!(parent, "CommandName") || outer(1) == "CommandName" =>
                {
                    return Some(Function);
                }
                "WORD" | "ESCAPED" | "PSingle" | "PQuote" | "AQuote" => return Some(String),
                _ => {}
            },
            "php" => match kind {
                "HtmlText" => return None,
                "VARIABLE" if parent == "Parameter" => return Some(Parameter),
                "VARIABLE" | "StringVar" => return Some(Variable),
                "MethodName" => return Some(Method),
                "CommentClose" => return Some(Comment),
                _ => {}
            },
            "ruby" if kind == "DefName" => return Some(Method),
            "ruby" if parent == "MethodName" && outer(1) == "MemberTail" => return Some(member(2)),
            "julia" => match kind {
                "BangName" => return Some(Function),
                "IndexLimit" => return Some(Keyword),
                _ if matches!(parent, "StringMacroTail" | "MacroLiteral") => return Some(String),
                "IDENT" if matches!(parent, "FuncDeclName" | "ShortFuncDeclName") => {
                    return Some(Function);
                }
                "IDENT" if parent == "NamedParamName" => return Some(Parameter),
                _ => {}
            },
            "ql_dbscheme" if field == Some("name") && parent == "Column" => return Some(Property),
            "ql" if kind == "AGGREGATE" => {
                return Some(if parent == "AggregateExpr" {
                    Function
                } else {
                    Variable
                });
            }
            _ => {}
        }

        // These slots admit literal strings and keyword tokens as names.
        match (parent, field) {
            ("Pair", Some("key")) | ("PropertyKeyKey", _) => return Some(Property),
            ("StartTag" | "EndTag" | "VoidTag" | "SelfClosingElement", Some("name")) => {
                return Some(Tag);
            }
            ("PropertyName", _) => {
                return Some(match outer(1) {
                    "JsxName" if matches!(outer(2), "JsxAttribute" | "JsxNamedAttribute") => {
                        Attribute
                    }
                    "JsxName" => Tag,
                    "ImportNameName" | "ImportNameAlias" => Variable,
                    "MemberTail" | "OptionalTail" => member(2),
                    "PropertyKeyKey"
                        if ancestor(3).is_some_and(|n| {
                            matches!(
                                self.node_name(&n),
                                "ClassMember" | "Property" | "PropertySignature"
                            ) && n.children(self.text).iter().any(|child| {
                                matches!(self.node_name(child), "ParamList" | "MethodSignature")
                            })
                        }) =>
                    {
                        Method
                    }
                    _ => Property,
                });
            }
            ("Attribute", Some("name")) if self.language == "html" => return Some(Attribute),
            ("Text" | "ScriptContent" | "StyleContent" | "TitleContent" | "TextareaContent", _)
                if self.language == "html" =>
            {
                return None;
            }
            ("RegExpLiteral", _) => return Some(Regexp),
            _ => {}
        }

        Some(match kind {
            "IDENT" | "PrivateIdent" | "UpperName" => match (parent, field) {
                ("NameExpr", _) if self.is_callee(node) => Function,
                ("NameExpr", _) if outer(1) == "ArrowParameters" => Parameter,
                ("NameExpr", _) if outer(1) == "PathExpr" => Namespace,
                ("NameExpr", _) if outer(1) == "StructExpr" => Type,
                (
                    "FuncDef" | "FuncDecl" | "FunctionItem" | "FunctionExpr" | "FunctionCall",
                    Some("name"),
                ) => Function,
                ("PredicateDecl" | "ShortFuncDecl" | "MacroDecl", Some("name")) => Function,
                ("ConstructorDecl" | "MethodDecl", Some("name")) => Method,
                ("ModuleDecl", Some("name")) => Namespace,
                ("Table" | "NewtypeDecl", Some("name")) => Type,
                ("ParamName" | "NamedParam" | "Parameter" | "LambdaParam", _) => Parameter,
                ("AttrTail" | "MemberTail" | "FieldTail" | "SelectorOrTypeAssert", _) => member(1),
                ("MemberTailMember", _) => member(2),
                ("PathTail", _) if ancestor(1).is_some_and(|n| self.is_callee(&n)) => Function,
                ("PathTail", _) if outer(2) == "PathExpr" => Namespace,
                ("StructField" | "FieldDecl" | "PropertyDecl" | "FieldValue", _) => Property,
                ("Variable", _) if (1..=3).any(|i| outer(i) == "FieldDecl") => Property,
                ("PackageClause" | "NamespaceDecl" | "QualifiedName" | "ModuleItem", _) => {
                    Namespace
                }
                ("NamedType", _) if outer(1) == "NamespaceDecl" => Namespace,
                (
                    "TypeSpec" | "TypeSegment" | "NamedType" | "TypeParam" | "TypeParamInner"
                    | "QualifiedType" | "TypedefName" | "TemplateType" | "GenericParam"
                    | "TypeParamItem",
                    _,
                ) => Type,
                (
                    "ClassDef" | "ClassDecl" | "ClassExpr" | "EnumDecl" | "RecordDecl"
                    | "StructDecl" | "StructItem" | "EnumItem" | "TraitItem" | "TypeItem"
                    | "InterfaceDecl" | "TypeAliasDecl" | "TypeAliasStmt",
                    Some("name"),
                ) => Type,
                ("WhereClause" | "UnionDecl" | "InferType", Some("name")) => Type,
                ("AsTail", Some("operator")) => Keyword,
                ("NamespaceImport", Some("name")) => Namespace,
                ("NamespaceImport", None) => Keyword,
                // Soft keywords are IDENT tokens only in specific slots.
                // For example, match and case remain legal Python variable names.
                ("MatchStmt" | "CaseBlock" | "TypeAliasStmt", None)
                    if self.language == "python" =>
                {
                    Keyword
                }
                ("RecordDecl" | "WhereClause" | "UnionDecl" | "WhenClause" | "AwaitExpr", None)
                    if self.language == "csharp" =>
                {
                    Keyword
                }
                (
                    "InterfaceDecl" | "TypeAliasDecl" | "EnumDecl" | "InferType" | "AmbientDecl"
                    | "FuncDecl" | "FunctionExpr" | "ClassMember" | "AsyncParam"
                    | "AsyncParameters",
                    None,
                ) if matches!(self.language, "javascript" | "typescript" | "tsx") => Keyword,
                ("", None)
                    if matches!(self.language, "javascript" | "typescript" | "tsx")
                        && matches!(outer(1), "ImportDecl" | "ExportDecl" | "ImportName")
                        && matches!(token.text(self.text), "from" | "as") =>
                {
                    Keyword
                }
                ("TypeSelector", _) => Tag,
                ("ClassSelector" | "PseudoSelector" | "Declaration", _)
                    if self.language == "css" =>
                {
                    Property
                }
                _ => Variable,
            },
            "SYMBOL" if self.language == "lig" => match (parent, field) {
                ("FieldRule", Some("name")) => Property,
                ("RuleDecl" | "TokenDecl" | "TemplateDecl" | "RuleRef", Some("name")) => Type,
                ("ParamName" | "RuleParam" | "TemplateParam", _) => Parameter,
                ("RuleCall", Some("callee")) => Function,
                (_, Some("kind"))
                | ("FieldRule" | "RuleGroup" | "RuleDirective" | "TemplateDecl", _) => Keyword,
                ("Atom", _) if node.parent_slot_index() == Some(0) && outer(1) == "List" => Keyword,
                _ => Variable,
            },
            "COMMENT" | "LineComment" | "BlockComment" | "CommentText" | "SHEBANG" => Comment,
            "TRUE" | "FALSE" | "KwTrue" | "KwFalse" | "BoolTrue" | "BoolFalse" => Boolean,
            "NULL" | "KwNull" | "KwNone" | "KwNullptr" => Null,
            "BUILTIN" | "KwInt" | "KwFloat" | "KwDouble" | "KwLong" | "KwShort" | "KwChar"
            | "KwBool" | "KwBoolean" | "KwByte" => Type,
            "KwVoid" if !matches!(self.language, "javascript" | "typescript" | "tsx") => Type,
            "KEYWORD" | "AtName" | "AtImport" | "IMPORTANT" | "DIRECTIVE" | "QUALIFIER"
            | "AttributeKeyword" | "NonSealed" | "DOCTYPE" | "PROCESSING" | "ASM" | "EXTENSION" => {
                Keyword
            }
            _ if kind.starts_with("Kw") => Keyword,
            "REGEX" | "RawRegex" | "RegexpTail" => Regexp,
            "DBTYPE" => Type,
            "IVAR" | "GLOBAL" => Variable,
            "MODIFIER" | "QUANTIFIER" => Keyword,
            "TripleOpen" | "TripleText" | "TripleEnd" | "StringTick" | "CommandText"
            | "CommandEnd" | "DocName" | "DocLine" | "DocText" | "DocLabel" | "RoundText"
            | "SquareText" | "BraceText" | "AngleText" | "LiteralChar" => String,
            "STRING" | "SSTRING" | "TSTRING" | "TSSTRING" | "VERBATIM" | "CHAR" | "CHARACTER"
            | "RUNE" | "RawString" | "RawBytes" | "RawCString" | "TextBlock" | "TICK" | "CHUNK"
            | "TemplateEnd" | "AttrString" | "QUOTED" | "UNQUOTED" | "URL" | "VerbatimStart"
            | "VerbatimText" | "StringText" | "EndString" | "VEscape" | "VEnd" | "RawOpen"
            | "RawClose" | "RawStart" | "RawText" | "RawQuote" | "RawQuotes" | "RawDelimiter"
            | "FormatText" | "NormalOpen" | "ENTITY" => String,
            _ if kind.starts_with("Fstr") && kind.ends_with("brace") => Punctuation,
            _ if kind.starts_with("Fstr") => String,
            "NUMBER" | "INT" | "INTEGER" | "FLOAT" | "FLOATING" => Number,
            "HASH" if self.language == "css" => {
                if parent == "HashValue" {
                    Number
                } else {
                    Property
                }
            }
            "AttrName" => Attribute,
            "LIFETIME" => Parameter,
            "LPAREN" | "RPAREN" | "LBRACE" | "RBRACE" | "LBRACK" | "RBRACK" | "COLON" | "SEMI"
            | "COMMA" | "DOT" | "EndLt" | "SlashGt" | "JsxClose" | "JsxLt" | "JsxOpen"
            | "AttrOpen" | "AttrLt" => Punctuation,
            "LT" | "GT" | "SLASH" if self.language == "html" || parent.starts_with("Jsx") => {
                Punctuation
            }
            "MINUS" if outer(1) == "JsxName" => Punctuation,
            "BogusToken" => Invalid,
            "WS" | "NEWLINE" | "SPACE" | "AttrWs" | "AttrSpace" | "ValueSpace" | "JsxText"
            | "PhysNl" | "CONT" | "IgnoredLine" | "SkippedLine" | "Unknown" => return None,
            _ => Operator,
        })
    }
}
