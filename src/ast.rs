//! AST types for the zrsh parser.

#[derive(Debug, Clone, PartialEq)]
pub struct Word {
    pub raw: String,
    pub quoted: QuoteKind,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum QuoteKind {
    Unquoted,
    Mixed,
    Double,
    Single,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RedirectOp {
    Input,        // `<`
    Output,       // `>`
    Append,       // `>>`
    InputHereDoc, // `<<`
    DuplicateOut, // `>&`
    DuplicateIn,  // `<&`
    Clobber,      // `>|`: `>` that ignores `set -C`
    ReadWrite,    // `<>`
    OutputBoth,   // `&>`
    AppendBoth,   // `&>>`
}

#[derive(Debug, Clone, PartialEq)]
pub enum RedirectTarget {
    Word(Word),
    /// `expand` is false when the delimiter was quoted (`<<'EOF'`).
    HereDoc { delim: String, body: String, expand: bool },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Redirect {
    pub descriptor: Option<u8>,
    pub op: RedirectOp,
    pub target: RedirectTarget,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SimpleCommand {
    pub words: Vec<Word>,
    pub redirects: Vec<Redirect>,
    /// Source line the command starts on (`$LINENO`, `catch` line).
    pub line: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AndOrOp {
    And,
    Or,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CatchClause {
    pub var: Option<String>,
    pub body: Vec<Stmt>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Stmt {
    Simple(SimpleCommand),
    /// Two or more stages; every stage but the last runs in a subshell.
    Pipeline(Vec<Stmt>),
    AndOr {
        left: Box<Stmt>,
        op: AndOrOp,
        right: Box<Stmt>,
    },
    Not(Box<Stmt>),
    Group(Vec<Stmt>),
    If {
        cond: Vec<Stmt>,
        then_body: Vec<Stmt>,
        elif: Vec<(Vec<Stmt>, Vec<Stmt>)>,
        else_body: Option<Vec<Stmt>>,
    },
    While {
        cond: Option<Vec<Stmt>>,
        body: Vec<Stmt>,
        /// `until`: loop while the condition fails.
        until: bool,
    },
    For {
        var: String,
        list: Option<Vec<Word>>,
        body: Vec<Stmt>,
        /// Line of `for`, for `$LINENO` in the word list.
        line: u32,
    },
    Case {
        word: Word,
        /// Tried in order; the first matching item runs.
        items: Vec<CaseItem>,
        /// Line of `case`, for `$LINENO` in the word.
        line: u32,
    },
    FunctionDef {
        name: String,
        body: Vec<Stmt>,
    },
    Braced {
        body: Vec<Stmt>,
        catch: Option<CatchClause>,
        always: Option<Vec<Stmt>>,
    },
    /// A plain statement list in the current shell (a function body with
    /// redirects).
    Block(Vec<Stmt>),
    /// `cmd &`: runs asynchronously; `$!` is its process id.
    Background(Box<Stmt>),
    /// Compound command with redirects after it, e.g. `while ...; done <f`.
    Redirected {
        body: Box<Stmt>,
        redirects: Vec<Redirect>,
    },
}

impl Stmt {
    pub fn name(&self) -> &'static str {
        match self {
            Stmt::Simple(_) => "simple",
            Stmt::Pipeline(_) => "pipeline",
            Stmt::AndOr { .. } => "and-or",
            Stmt::Not(_) => "not",
            Stmt::Group(_) => "group",
            Stmt::If { .. } => "if",
            Stmt::While { .. } => "while",
            Stmt::For { .. } => "for",
            Stmt::Case { .. } => "case",
            Stmt::FunctionDef { .. } => "function-def",
            Stmt::Braced { .. } => "braced",
            Stmt::Redirected { body, .. } => body.name(),
            Stmt::Background(_) => "background",
            Stmt::Block(_) => "block",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CaseItem {
    pub patterns: Vec<Word>,
    pub body: Vec<Stmt>,
    /// Ended with `;&`: the next item's body runs too.
    pub fallthrough: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Program {
    pub stmts: Vec<Stmt>,
}
