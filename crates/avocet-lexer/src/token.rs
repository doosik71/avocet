use std::fmt;

use avocet_diag::ByteSpan;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Token {
    pub kind: TokenKind,
    pub span: ByteSpan,
    /// True if one or more newline characters appeared between the previous token and this token.
    pub leading_newline: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TokenKind {
    // Keywords
    Pub,
    Extern,
    Async,
    Fn,
    Let,
    Mut,
    Const,
    Struct,
    Enum,
    Trait,
    Impl,
    Use,
    As,
    Return,
    If,
    Else,
    Match,
    For,
    In,
    While,
    Defer,
    Requires,
    Ensures,
    Invariant,
    Old,
    Test,
    Assert,
    And,
    Or,
    Not,
    True,
    False,
    None,
    Ffi,
    Await,

    // Identifiers and Literals
    Ident(String),
    IntLit(String),
    FloatLit(String),
    StringLit(String),

    // Delimiters
    LParen,
    RParen,
    LBrace,
    RBrace,
    LBracket,
    RBracket,

    // Punctuation and Operators
    Comma,
    Colon,
    Dot,
    Arrow,
    FatArrow,
    Question,
    QuestionQuestion,
    Pipe,
    PipePipe,

    Eq,
    PlusEq,
    MinusEq,
    StarEq,
    SlashEq,

    EqEq,
    BangEq,
    Lt,
    LtEq,
    Gt,
    GtEq,

    Plus,
    Minus,
    Star,
    Slash,
    Percent,

    Eof,
}

impl TokenKind {
    pub fn describe(&self) -> &'static str {
        match self {
            Self::Pub => "'pub'",
            Self::Extern => "'extern'",
            Self::Async => "'async'",
            Self::Fn => "'fn'",
            Self::Let => "'let'",
            Self::Mut => "'mut'",
            Self::Const => "'const'",
            Self::Struct => "'struct'",
            Self::Enum => "'enum'",
            Self::Trait => "'trait'",
            Self::Impl => "'impl'",
            Self::Use => "'use'",
            Self::As => "'as'",
            Self::Return => "'return'",
            Self::If => "'if'",
            Self::Else => "'else'",
            Self::Match => "'match'",
            Self::For => "'for'",
            Self::In => "'in'",
            Self::While => "'while'",
            Self::Defer => "'defer'",
            Self::Requires => "'requires'",
            Self::Ensures => "'ensures'",
            Self::Invariant => "'invariant'",
            Self::Old => "'old'",
            Self::Test => "'test'",
            Self::Assert => "'assert'",
            Self::And => "'and'",
            Self::Or => "'or'",
            Self::Not => "'not'",
            Self::True => "'true'",
            Self::False => "'false'",
            Self::None => "'none'",
            Self::Ffi => "'ffi'",
            Self::Await => "'await'",
            Self::Ident(_) => "identifier",
            Self::IntLit(_) => "integer literal",
            Self::FloatLit(_) => "float literal",
            Self::StringLit(_) => "string literal",
            Self::LParen => "'('",
            Self::RParen => "')'",
            Self::LBrace => "'{'",
            Self::RBrace => "'}'",
            Self::LBracket => "'['",
            Self::RBracket => "']'",
            Self::Comma => "','",
            Self::Colon => "':'",
            Self::Dot => "'.'",
            Self::Arrow => "'->'",
            Self::FatArrow => "'=>'",
            Self::Question => "'?'",
            Self::QuestionQuestion => "'??'",
            Self::Pipe => "'|'",
            Self::PipePipe => "'||'",
            Self::Eq => "'='",
            Self::PlusEq => "'+='",
            Self::MinusEq => "'-='",
            Self::StarEq => "'*='",
            Self::SlashEq => "'/='",
            Self::EqEq => "'=='",
            Self::BangEq => "'!='",
            Self::Lt => "'<'",
            Self::LtEq => "'<='",
            Self::Gt => "'>'",
            Self::GtEq => "'>='",
            Self::Plus => "'+'",
            Self::Minus => "'-'",
            Self::Star => "'*'",
            Self::Slash => "'/'",
            Self::Percent => "'%'",
            Self::Eof => "end of file",
        }
    }
}

impl fmt::Display for TokenKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ident(s) => write!(f, "identifier '{s}'"),
            Self::IntLit(s) => write!(f, "integer '{s}'"),
            Self::FloatLit(s) => write!(f, "float '{s}'"),
            Self::StringLit(s) => write!(f, "string \"{s}\""),
            _ => f.write_str(self.describe()),
        }
    }
}
