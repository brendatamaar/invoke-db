# B3 — Identifier Quoting (Invoke DB, `crates/db-sql`)
# ====================================================
#
# Model + machine-checked proof that quoting an identifier for a dialect and
# then lexing it back with that dialect's quoted-identifier lexer yields
# EXACTLY ONE identifier token, equal to the original name, with nothing left
# over:
#
#   for all d: Dialect, name: +List<Ch>  with  is_valid_ident(name) == True:
#     lex_quoted_ident(d, quote_ident(d, name)) == Ok{name, []}
#
# Character model
# ---------------
# The checker works over an abstract alphabet `Ch`. The Rust side classifies
# each `char` 1-to-1 into it:
#   '"'   -> DQuote{}          (the Postgres / SQLite identifier delimiter)
#   '`'   -> Backtick{}        (the MySQL identifier delimiter)
#   '\0'  -> Nul{}             (forbidden in identifiers by every dialect)
#   other -> Plain{code}       (any other Unicode scalar value, `code` = its
#                               scalar value; letters, digits, spaces, dots,
#                               `[`, `]`, the *other* dialect's quote, ...)
# So a `Plain{code}` never carries '"', '`' or NUL: those three always have
# their own constructor.
#
# Dialect rules (mirrors the real servers)
# ----------------------------------------
#   Postgres, SQLite : "name"   with  "  escaped as  ""
#   MySQL            : `name`   with  `  escaped as  ``
# The other dialect's quote character is an ordinary character inside the
# quotes (e.g. "a`b" is a valid Postgres identifier).
#
# Run:
#   bend specs/bend/quote_identifier.bend --check-only
#   bend specs/bend/quote_identifier.bend --verdict

import Base

# Types
# -----

type Dialect is Data:
  Postgres{}
  MySQL{}
  SQLite{}

type Ch is Data:
  DQuote{}
  Backtick{}
  Nul{}
  Plain{code: U32}

# The quoting convention a dialect uses for identifiers.
type QuoteStyle is Data:
  DoubleQuoted{}
  BacktickQuoted{}

type LexError is Data:
  ExpectedQuote{}  # input does not start with the dialect's delimiter
  Unterminated{}   # input ended before the closing delimiter
  NulInIdent{}     # a NUL appeared inside the quotes
  EmptyIdent{}     # `""` / ``` `` ```: zero-length identifier

# Result of lexing one quoted identifier from the front of an input:
# `Ok{name, rest}` = one identifier token with unescaped `name`, and `rest`
# is the input that follows the closing delimiter.
type Lexed is Data:
  Ok{name: +List<Ch>, rest: +List<Ch>}
  Err{error: LexError}

# Dialect -> quoting convention
# -----------------------------

def style(d: Dialect) -> QuoteStyle:
  match d:
    case Postgres{}:
      DoubleQuoted{}
    case MySQL{}:
      BacktickQuoted{}
    case SQLite{}:
      DoubleQuoted{}

def delim(s: QuoteStyle) -> Ch:
  match s:
    case DoubleQuoted{}:
      DQuote{}
    case BacktickQuoted{}:
      Backtick{}

# Validity of an identifier name: non-empty and free of NUL.
# ----------------------------------------------------------

def no_nul(xs: +List<Ch>) -> Bool:
  match xs:
    case Nil{}:
      True{}
    case Con{c, t}:
      match c:
        case DQuote{}:
          no_nul(t)
        case Backtick{}:
          no_nul(t)
        case Nul{}:
          False{}
        case Plain{x}:
          no_nul(t)

def is_valid_ident(xs: +List<Ch>) -> Bool:
  match xs:
    case Nil{}:
      False{}
    case Con{c, t}:
      no_nul(c <> t)

# Quoting
# -------

# Escapes every delimiter of style `s` in `name` (doubling it) and appends the
# closing delimiter.
def escape_close(+s: QuoteStyle, name: +List<Ch>) -> +List<Ch>:
  match s name:
    case DoubleQuoted{} Nil{}:
      [DQuote{}]
    case BacktickQuoted{} Nil{}:
      [Backtick{}]
    case DoubleQuoted{} Con{c, t}:
      match c:
        case DQuote{}:
          DQuote{} <> DQuote{} <> escape_close(s, t)
        case Backtick{}:
          Backtick{} <> escape_close(s, t)
        case Nul{}:
          Nul{} <> escape_close(s, t)
        case Plain{x}:
          Plain{x} <> escape_close(s, t)
    case BacktickQuoted{} Con{c, t}:
      match c:
        case DQuote{}:
          DQuote{} <> escape_close(s, t)
        case Backtick{}:
          Backtick{} <> Backtick{} <> escape_close(s, t)
        case Nul{}:
          Nul{} <> escape_close(s, t)
        case Plain{x}:
          Plain{x} <> escape_close(s, t)

def quote_style(+s: QuoteStyle, name: +List<Ch>) -> +List<Ch>:
  delim(s) <> escape_close(s, name)

# quote_ident(d, name) = open-delim ++ escape(name) ++ close-delim
def quote_ident(d: Dialect, name: +List<Ch>) -> +List<Ch>:
  quote_style(style(d), name)

# Lexing
# ------

# Prepends a character to the name of a successful lex.
def push(c: Ch, r: Lexed) -> Lexed:
  match r:
    case Ok{name, rest}:
      Ok{c <> name, rest}
    case Err{e}:
      Err{e}

# Body of a quoted identifier, after the opening delimiter.
# `pend == True` means the previous character was a delimiter whose meaning
# (closing delimiter, or first half of an escaped pair) is not yet decided.
def lex_body(+s: QuoteStyle, input: +List<Ch>, pend: Bool) -> Lexed:
  match s input pend:
    case _ Nil{} False{}:
      Err{Unterminated{}}
    case _ Nil{} True{}:
      Ok{[], []}
    case DoubleQuoted{} Con{DQuote{}, t} False{}:
      lex_body(s, t, True{})
    case DoubleQuoted{} Con{Backtick{}, t} False{}:
      push(Backtick{}, lex_body(s, t, False{}))
    case DoubleQuoted{} Con{Nul{}, t} False{}:
      Err{NulInIdent{}}
    case DoubleQuoted{} Con{Plain{x}, t} False{}:
      push(Plain{x}, lex_body(s, t, False{}))
    case BacktickQuoted{} Con{DQuote{}, t} False{}:
      push(DQuote{}, lex_body(s, t, False{}))
    case BacktickQuoted{} Con{Backtick{}, t} False{}:
      lex_body(s, t, True{})
    case BacktickQuoted{} Con{Nul{}, t} False{}:
      Err{NulInIdent{}}
    case BacktickQuoted{} Con{Plain{x}, t} False{}:
      push(Plain{x}, lex_body(s, t, False{}))
    case DoubleQuoted{} Con{DQuote{}, t} True{}:
      push(DQuote{}, lex_body(s, t, False{}))
    case DoubleQuoted{} Con{Backtick{}, t} True{}:
      Ok{[], Backtick{} <> t}
    case DoubleQuoted{} Con{Nul{}, t} True{}:
      Ok{[], Nul{} <> t}
    case DoubleQuoted{} Con{Plain{x}, t} True{}:
      Ok{[], Plain{x} <> t}
    case BacktickQuoted{} Con{DQuote{}, t} True{}:
      Ok{[], DQuote{} <> t}
    case BacktickQuoted{} Con{Backtick{}, t} True{}:
      push(Backtick{}, lex_body(s, t, False{}))
    case BacktickQuoted{} Con{Nul{}, t} True{}:
      Ok{[], Nul{} <> t}
    case BacktickQuoted{} Con{Plain{x}, t} True{}:
      Ok{[], Plain{x} <> t}

# Rejects the zero-length identifier.
def non_empty(r: Lexed) -> Lexed:
  match r:
    case Ok{name, rest}:
      match name:
        case Nil{}:
          Err{EmptyIdent{}}
        case Con{h, t}:
          Ok{h <> t, rest}
    case Err{e}:
      Err{e}

def lex_style(+s: QuoteStyle, input: +List<Ch>) -> Lexed:
  match s input:
    case _ Nil{}:
      Err{ExpectedQuote{}}
    case DoubleQuoted{} Con{c, t}:
      match c:
        case DQuote{}:
          non_empty(lex_body(s, t, False{}))
        case Backtick{}:
          Err{ExpectedQuote{}}
        case Nul{}:
          Err{ExpectedQuote{}}
        case Plain{x}:
          Err{ExpectedQuote{}}
    case BacktickQuoted{} Con{c, t}:
      match c:
        case DQuote{}:
          Err{ExpectedQuote{}}
        case Backtick{}:
          non_empty(lex_body(s, t, False{}))
        case Nul{}:
          Err{ExpectedQuote{}}
        case Plain{x}:
          Err{ExpectedQuote{}}

# Lexes exactly one quoted identifier of dialect `d` from the front of `input`.
def lex_quoted_ident(d: Dialect, input: +List<Ch>) -> Lexed:
  lex_style(style(d), input)

# Logic helpers
# -------------

def BoolDisc(P: Type, b: Bool) -> Type:
  match b:
    case False{}:
      Unit
    case True{}:
      P

# `False == True` is absurd: it proves anything.
law absurd_ft:
  for -P: Type
  for e: {False{} == True{} : Bool}
  P

def absurd_ft(P, e):
  %e : BoolDisc(P, _)
  Unit{}

# Proofs
# ------

# Congruence for `push`, used for the "ordinary character" steps.
law push_cong:
  for -c: Ch
  for -r: Lexed
  for -name: +List<Ch>
  for e: {r == Ok{name, []} : Lexed}
  {push(c, r) == Ok{c <> name, []} : Lexed}

def push_cong(c, r, name, e):
  Equal.cong(Lexed, Lexed, x => push(c, x), r, Ok{name, []}, e)

# Core lemma: the body lexer inverts `escape_close` for every NUL-free name,
# consuming the whole input (empty remainder).
law lex_body_escape:
  for s: QuoteStyle
  for name: +List<Ch>
  for h: {no_nul(name) == True{} : Bool}
  {lex_body(s, escape_close(s, name), False{}) == Ok{name, []} : Lexed}

def lex_body_escape(s, name, h):
  match s name:
    case DoubleQuoted{} Nil{}:
      {==}
    case BacktickQuoted{} Nil{}:
      {==}
    case DoubleQuoted{} Con{c, t}:
      match c:
        case DQuote{}:
          push_cong(DQuote{},
            lex_body(DoubleQuoted{}, escape_close(DoubleQuoted{}, t), False{}),
            t, lex_body_escape(DoubleQuoted{}, t, h))
        case Backtick{}:
          push_cong(Backtick{},
            lex_body(DoubleQuoted{}, escape_close(DoubleQuoted{}, t), False{}),
            t, lex_body_escape(DoubleQuoted{}, t, h))
        case Nul{}:
          absurd_ft({lex_body(DoubleQuoted{},
              escape_close(DoubleQuoted{}, Nul{} <> t), False{})
            == Ok{Nul{} <> t, []} : Lexed}, h)
        case Plain{x}:
          push_cong(Plain{x},
            lex_body(DoubleQuoted{}, escape_close(DoubleQuoted{}, t), False{}),
            t, lex_body_escape(DoubleQuoted{}, t, h))
    case BacktickQuoted{} Con{c, t}:
      match c:
        case DQuote{}:
          push_cong(DQuote{},
            lex_body(BacktickQuoted{}, escape_close(BacktickQuoted{}, t), False{}),
            t, lex_body_escape(BacktickQuoted{}, t, h))
        case Backtick{}:
          push_cong(Backtick{},
            lex_body(BacktickQuoted{}, escape_close(BacktickQuoted{}, t), False{}),
            t, lex_body_escape(BacktickQuoted{}, t, h))
        case Nul{}:
          absurd_ft({lex_body(BacktickQuoted{},
              escape_close(BacktickQuoted{}, Nul{} <> t), False{})
            == Ok{Nul{} <> t, []} : Lexed}, h)
        case Plain{x}:
          push_cong(Plain{x},
            lex_body(BacktickQuoted{}, escape_close(BacktickQuoted{}, t), False{}),
            t, lex_body_escape(BacktickQuoted{}, t, h))

# Round trip for a quoting style.
law roundtrip_style:
  for s: QuoteStyle
  for name: +List<Ch>
  for h: {is_valid_ident(name) == True{} : Bool}
  {lex_style(s, quote_style(s, name)) == Ok{name, []} : Lexed}

def roundtrip_style(s, name, h):
  match s name:
    case _ Nil{}:
      absurd_ft({lex_style(s, quote_style(s, Nil{})) == Ok{Nil{}, []} : Lexed}, h)
    case DoubleQuoted{} Con{c, t}:
      Equal.cong(Lexed, Lexed, r => non_empty(r),
        lex_body(DoubleQuoted{}, escape_close(DoubleQuoted{}, c <> t), False{}),
        Ok{c <> t, []},
        lex_body_escape(DoubleQuoted{}, c <> t, h))
    case BacktickQuoted{} Con{c, t}:
      Equal.cong(Lexed, Lexed, r => non_empty(r),
        lex_body(BacktickQuoted{}, escape_close(BacktickQuoted{}, c <> t), False{}),
        Ok{c <> t, []},
        lex_body_escape(BacktickQuoted{}, c <> t, h))

# B3 MAIN THEOREM
# ---------------
# For every dialect and every valid identifier name (non-empty, no NUL),
# quoting then lexing yields exactly one identifier token equal to `name`,
# and the remainder is empty: the quoted text is one token, nothing leaks.
law quote_ident_roundtrip:
  for d: Dialect
  for name: +List<Ch>
  for h: {is_valid_ident(name) == True{} : Bool}
  {lex_quoted_ident(d, quote_ident(d, name)) == Ok{name, []} : Lexed}

def quote_ident_roundtrip(d, name, h):
  match d:
    case Postgres{}:
      roundtrip_style(DoubleQuoted{}, name, h)
    case MySQL{}:
      roundtrip_style(BacktickQuoted{}, name, h)
    case SQLite{}:
      roundtrip_style(DoubleQuoted{}, name, h)

# Concrete witnesses (checked by evaluation)
# ------------------------------------------

# Postgres: a"b  ->  "a""b"  ->  Ok{a"b, []}
law example_pg_embedded_quote:
  {lex_quoted_ident(Postgres{}, quote_ident(Postgres{}, [Plain{97}, DQuote{}, Plain{98}]))
    == Ok{[Plain{97}, DQuote{}, Plain{98}], []} : Lexed}

def example_pg_embedded_quote():
  {==}

law example_pg_quoted_text:
  {quote_ident(Postgres{}, [Plain{97}, DQuote{}, Plain{98}])
    == [DQuote{}, Plain{97}, DQuote{}, DQuote{}, Plain{98}, DQuote{}] : +List<Ch>}

def example_pg_quoted_text():
  {==}

# MySQL: a`b  ->  `a``b`
law example_mysql_quoted_text:
  {quote_ident(MySQL{}, [Plain{97}, Backtick{}, Plain{98}])
    == [Backtick{}, Plain{97}, Backtick{}, Backtick{}, Plain{98}, Backtick{}] : +List<Ch>}

def example_mysql_quoted_text():
  {==}

# Lexer stops after the closing delimiter: "a" b  ->  Ok{a, [' ', b]}
law example_lex_rest:
  {lex_quoted_ident(SQLite{}, [DQuote{}, Plain{97}, DQuote{}, Plain{32}, Plain{98}])
    == Ok{[Plain{97}], [Plain{32}, Plain{98}]} : Lexed}

def example_lex_rest():
  {==}

# Empty and NUL identifiers are rejected by the lexer.
law example_empty_rejected:
  {lex_quoted_ident(Postgres{}, [DQuote{}, DQuote{}]) == Err{EmptyIdent{}} : Lexed}

def example_empty_rejected():
  {==}

law example_nul_rejected:
  {lex_quoted_ident(MySQL{}, [Backtick{}, Nul{}, Backtick{}]) == Err{NulInIdent{}} : Lexed}

def example_nul_rejected():
  {==}
