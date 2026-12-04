# B4 — Named-Parameter Mapping for MySQL (Invoke DB, `crates/db-sql`)
# ===================================================================
#
# MySQL only understands positional `?` placeholders, while Invoke DB lets the
# user write named parameters `:name`. Before execution, `db-sql` turns the
# lexed token stream into
#   * `rewrite_mysql(tokens)`  : the stream with every `:name` replaced by `?`
#   * `extract_params(tokens)` : the ordered binding list of parameter names
# and the driver binds value i of the binding list to the i-th `?`.
#
# This file models both functions over the token stream produced by the SQL
# lexer (B1) and proves, for ALL token streams:
#
#   1. Count   : #`?` in rewrite_mysql(ts) == length(extract_params(ts))
#   2. Order   : extract_params(ts)[i] == name of the i-th `:name` in ts
#                (repeats included), the `?` sit exactly where the `:name`
#                tokens were, and binding the list back into the `?`s
#                reconstructs `ts` exactly.
#   3. Verbatim: `::type` (PgCast), StringLit and Comment (and Other) tokens
#                are emitted unchanged, never become `?`, and never enter the
#                binding list.
#
# Token model
# -----------
# Lexing (B1) already separated `::int` (one PgCast token) from `:name`
# (one Param token) and swallowed `':x'` / `-- :x` into StringLit / Comment,
# so a `:` inside a cast, string or comment never surfaces as a `Param`.
# Payloads are the verbatim source text of the token (or the parameter name,
# without the leading `:`).
#
# Run:
#   bend specs/bend/param_mapping.bend --check-only
#   bend specs/bend/param_mapping.bend --verdict

import Base

# Types
# -----

# Input token (named-parameter SQL, after lexing).
type Token is Data:
  Param{name: String}          # :name
  PgCast{type_name: String}    # ::type   (Postgres cast)
  StringLit{text: String}      # '...'
  Comment{text: String}        # -- ...  /  /* ... */
  Other{text: String}          # keywords, identifiers, punctuation, spaces

# Output token (MySQL positional SQL).
type OutTok is Data:
  Placeholder{}                # ?
  Verbatim{tok: Token}         # an input token emitted unchanged

# The rewrite
# -----------

def rewrite_tok(t: Token) -> OutTok:
  match t:
    case Param{n}:
      Placeholder{}
    case PgCast{x}:
      Verbatim{PgCast{x}}
    case StringLit{x}:
      Verbatim{StringLit{x}}
    case Comment{x}:
      Verbatim{Comment{x}}
    case Other{x}:
      Verbatim{Other{x}}

def rewrite_mysql(ts: +List<Token>) -> +List<OutTok>:
  match ts:
    case Nil{}:
      []
    case Con{t, rest}:
      rewrite_tok(t) <> rewrite_mysql(rest)

def extract_params(ts: +List<Token>) -> +List<String>:
  match ts:
    case Nil{}:
      []
    case Con{Param{n}, rest}:
      n <> extract_params(rest)
    case Con{PgCast{x}, rest}:
      extract_params(rest)
    case Con{StringLit{x}, rest}:
      extract_params(rest)
    case Con{Comment{x}, rest}:
      extract_params(rest)
    case Con{Other{x}, rest}:
      extract_params(rest)

# Observers used to state the laws
# --------------------------------

def is_param(t: Token) -> Bool:
  match t:
    case Param{n}:
      True{}
    case PgCast{x}:
      False{}
    case StringLit{x}:
      False{}
    case Comment{x}:
      False{}
    case Other{x}:
      False{}

def count_placeholders(out: +List<OutTok>) -> Nat:
  match out:
    case Nil{}:
      0n
    case Con{Placeholder{}, rest}:
      1n+count_placeholders(rest)
    case Con{Verbatim{t}, rest}:
      count_placeholders(rest)

def names_length(xs: +List<String>) -> Nat:
  List.length(&2, String, xs)

# i-th element of the binding list.
def nth_name(xs: +List<String>, i: Nat) -> +Maybe<String>:
  match xs:
    case Nil{}:
      None{}
    case Con{h, t}:
      match i:
        case 0n:
          Some{h}
        case 1n+j:
          nth_name(t, j)

# Specification of "the i-th `:name` occurrence" read straight off the input
# stream (independent of `extract_params`).
def nth_param_occurrence(ts: +List<Token>, i: Nat) -> +Maybe<String>:
  match ts:
    case Nil{}:
      None{}
    case Con{Param{n}, rest}:
      match i:
        case 0n:
          Some{n}
        case 1n+j:
          nth_param_occurrence(rest, j)
    case Con{PgCast{x}, rest}:
      nth_param_occurrence(rest, i)
    case Con{StringLit{x}, rest}:
      nth_param_occurrence(rest, i)
    case Con{Comment{x}, rest}:
      nth_param_occurrence(rest, i)
    case Con{Other{x}, rest}:
      nth_param_occurrence(rest, i)

# Stream positions (counted from `k`) of `:name` tokens in the input ...
def param_positions(ts: +List<Token>, +k: Nat) -> +List<Nat>:
  match ts:
    case Nil{}:
      []
    case Con{Param{n}, rest}:
      k <> param_positions(rest, 1n+k)
    case Con{PgCast{x}, rest}:
      param_positions(rest, 1n+k)
    case Con{StringLit{x}, rest}:
      param_positions(rest, 1n+k)
    case Con{Comment{x}, rest}:
      param_positions(rest, 1n+k)
    case Con{Other{x}, rest}:
      param_positions(rest, 1n+k)

# ... and of `?` tokens in the output.
def placeholder_positions(out: +List<OutTok>, +k: Nat) -> +List<Nat>:
  match out:
    case Nil{}:
      []
    case Con{Placeholder{}, rest}:
      k <> placeholder_positions(rest, 1n+k)
    case Con{Verbatim{t}, rest}:
      placeholder_positions(rest, 1n+k)

def tok_at(ts: +List<Token>, k: Nat) -> +Maybe<Token>:
  match ts:
    case Nil{}:
      None{}
    case Con{h, t}:
      match k:
        case 0n:
          Some{h}
        case 1n+j:
          tok_at(t, j)

def out_at(out: +List<OutTok>, k: Nat) -> +Maybe<OutTok>:
  match out:
    case Nil{}:
      None{}
    case Con{h, t}:
      match k:
        case 0n:
          Some{h}
        case 1n+j:
          out_at(t, j)

def rewrite_at(m: +Maybe<Token>) -> +Maybe<OutTok>:
  match m:
    case None{}:
      None{}
    case Some{t}:
      Some{rewrite_tok(t)}

# Driver-side binding: substitutes the binding list into the `?`s, in order,
# turning each `?` back into `:name`. Fails on too few or too many names.
def cons_some(t: Token, m: +Maybe<+List<Token>>) -> +Maybe<+List<Token>>:
  match m:
    case None{}:
      None{}
    case Some{xs}:
      Some{t <> xs}

def bind_back(out: +List<OutTok>, names: +List<String>) -> +Maybe<+List<Token>>:
  match out names:
    case Nil{} Nil{}:
      Some{[]}
    case Nil{} Con{n, ns}:
      None{}
    case Con{Placeholder{}, rest} Nil{}:
      None{}
    case Con{Placeholder{}, rest} Con{n, ns}:
      cons_some(Param{n}, bind_back(rest, ns))
    case Con{Verbatim{t}, rest} _:
      cons_some(t, bind_back(rest, names))

def cat(xs: +List<Token>, ys: +List<Token>) -> +List<Token>:
  List.append(&2, Token, xs, ys)

# Logic helpers
# -------------

def BoolDisc(P: Type, b: Bool) -> Type:
  match b:
    case False{}:
      P
    case True{}:
      Unit

# `True == False` is absurd: it proves anything.
law absurd_tf:
  for -P: Type
  for e: {True{} == False{} : Bool}
  P

def absurd_tf(P, e):
  %e : BoolDisc(P, _)
  Unit{}

# =====================================================================
# Law 1 — Count preservation
# =====================================================================

law count_preserved:
  for ts: +List<Token>
  {count_placeholders(rewrite_mysql(ts)) == names_length(extract_params(ts)) : Nat}

def count_preserved(ts):
  match ts:
    case Nil{}:
      {==}
    case Con{Param{n}, rest}:
      Equal.cong(Nat, Nat, x => 1n+x,
        count_placeholders(rewrite_mysql(rest)),
        names_length(extract_params(rest)),
        count_preserved(rest))
    case Con{PgCast{x}, rest}:
      count_preserved(rest)
    case Con{StringLit{x}, rest}:
      count_preserved(rest)
    case Con{Comment{x}, rest}:
      count_preserved(rest)
    case Con{Other{x}, rest}:
      count_preserved(rest)

# =====================================================================
# Law 2 — Order preservation
# =====================================================================

# 2a. Binding-list slot i holds the name of the i-th `:name` occurrence
#     (repeated names occupy one slot per occurrence).
law order_preserved:
  for ts: +List<Token>
  for i: Nat
  {nth_name(extract_params(ts), i) == nth_param_occurrence(ts, i) : +Maybe<String>}

def order_preserved(ts, i):
  match ts:
    case Nil{}:
      {==}
    case Con{Param{n}, rest}:
      match i:
        case 0n:
          {==}
        case 1n+j:
          order_preserved(rest, j)
    case Con{PgCast{x}, rest}:
      order_preserved(rest, i)
    case Con{StringLit{x}, rest}:
      order_preserved(rest, i)
    case Con{Comment{x}, rest}:
      order_preserved(rest, i)
    case Con{Other{x}, rest}:
      order_preserved(rest, i)

# 2b. The `?` placeholders sit exactly at the stream positions of the `:name`
#     tokens (so the j-th `?` is the j-th `:name`).
law positions_preserved:
  for ts: +List<Token>
  for k: Nat
  {placeholder_positions(rewrite_mysql(ts), k) == param_positions(ts, k) : +List<Nat>}

def positions_preserved(ts, k):
  match ts:
    case Nil{}:
      {==}
    case Con{Param{n}, rest}:
      Equal.cong(+List<Nat>, +List<Nat>, xs => k <> xs,
        placeholder_positions(rewrite_mysql(rest), 1n+k),
        param_positions(rest, 1n+k),
        positions_preserved(rest, 1n+k))
    case Con{PgCast{x}, rest}:
      positions_preserved(rest, 1n+k)
    case Con{StringLit{x}, rest}:
      positions_preserved(rest, 1n+k)
    case Con{Comment{x}, rest}:
      positions_preserved(rest, 1n+k)
    case Con{Other{x}, rest}:
      positions_preserved(rest, 1n+k)

# 2c. Binding round trip: putting the binding list back into the `?`s, in
#     order, reconstructs the original stream exactly. This rules out any
#     count mismatch (too few / too many names makes `bind_back` fail) and
#     any reordering or misplacement of names.
law binding_roundtrip:
  for ts: +List<Token>
  {bind_back(rewrite_mysql(ts), extract_params(ts)) == Some{ts} : +Maybe<+List<Token>>}

def binding_roundtrip(ts):
  match ts:
    case Nil{}:
      {==}
    case Con{Param{n}, rest}:
      Equal.cong(+Maybe<+List<Token>>, +Maybe<+List<Token>>,
        m => cons_some(Param{n}, m),
        bind_back(rewrite_mysql(rest), extract_params(rest)),
        Some{rest},
        binding_roundtrip(rest))
    case Con{PgCast{x}, rest}:
      Equal.cong(+Maybe<+List<Token>>, +Maybe<+List<Token>>,
        m => cons_some(PgCast{x}, m),
        bind_back(rewrite_mysql(rest), extract_params(rest)),
        Some{rest},
        binding_roundtrip(rest))
    case Con{StringLit{x}, rest}:
      Equal.cong(+Maybe<+List<Token>>, +Maybe<+List<Token>>,
        m => cons_some(StringLit{x}, m),
        bind_back(rewrite_mysql(rest), extract_params(rest)),
        Some{rest},
        binding_roundtrip(rest))
    case Con{Comment{x}, rest}:
      Equal.cong(+Maybe<+List<Token>>, +Maybe<+List<Token>>,
        m => cons_some(Comment{x}, m),
        bind_back(rewrite_mysql(rest), extract_params(rest)),
        Some{rest},
        binding_roundtrip(rest))
    case Con{Other{x}, rest}:
      Equal.cong(+Maybe<+List<Token>>, +Maybe<+List<Token>>,
        m => cons_some(Other{x}, m),
        bind_back(rewrite_mysql(rest), extract_params(rest)),
        Some{rest},
        binding_roundtrip(rest))

# =====================================================================
# Law 3 — Non-param preservation
# =====================================================================

# 3a. Pointwise: output token k is exactly the rewrite of input token k
#     (the rewrite is length- and position-preserving).
law rewrite_pointwise:
  for ts: +List<Token>
  for k: Nat
  {out_at(rewrite_mysql(ts), k) == rewrite_at(tok_at(ts, k)) : +Maybe<OutTok>}

def rewrite_pointwise(ts, k):
  match ts:
    case Nil{}:
      {==}
    case Con{h, rest}:
      match k:
        case 0n:
          {==}
        case 1n+j:
          rewrite_pointwise(rest, j)

# 3b. A `::type` token at position k is emitted verbatim at position k.
law pgcast_preserved:
  for ts: +List<Token>
  for k: Nat
  for ty: String
  for h: {tok_at(ts, k) == Some{PgCast{ty}} : +Maybe<Token>}
  {out_at(rewrite_mysql(ts), k) == Some{Verbatim{PgCast{ty}}} : +Maybe<OutTok>}

def pgcast_preserved(ts, k, ty, h):
  Equal.trans(+Maybe<OutTok>,
    out_at(rewrite_mysql(ts), k),
    rewrite_at(tok_at(ts, k)),
    Some{Verbatim{PgCast{ty}}},
    rewrite_pointwise(ts, k),
    Equal.cong(+Maybe<Token>, +Maybe<OutTok>, m => rewrite_at(m),
      tok_at(ts, k), Some{PgCast{ty}}, h))

# 3c. A string literal at position k is emitted verbatim at position k.
law stringlit_preserved:
  for ts: +List<Token>
  for k: Nat
  for s: String
  for h: {tok_at(ts, k) == Some{StringLit{s}} : +Maybe<Token>}
  {out_at(rewrite_mysql(ts), k) == Some{Verbatim{StringLit{s}}} : +Maybe<OutTok>}

def stringlit_preserved(ts, k, s, h):
  Equal.trans(+Maybe<OutTok>,
    out_at(rewrite_mysql(ts), k),
    rewrite_at(tok_at(ts, k)),
    Some{Verbatim{StringLit{s}}},
    rewrite_pointwise(ts, k),
    Equal.cong(+Maybe<Token>, +Maybe<OutTok>, m => rewrite_at(m),
      tok_at(ts, k), Some{StringLit{s}}, h))

# 3d. A comment at position k is emitted verbatim at position k.
law comment_preserved:
  for ts: +List<Token>
  for k: Nat
  for c: String
  for h: {tok_at(ts, k) == Some{Comment{c}} : +Maybe<Token>}
  {out_at(rewrite_mysql(ts), k) == Some{Verbatim{Comment{c}}} : +Maybe<OutTok>}

def comment_preserved(ts, k, c, h):
  Equal.trans(+Maybe<OutTok>,
    out_at(rewrite_mysql(ts), k),
    rewrite_at(tok_at(ts, k)),
    Some{Verbatim{Comment{c}}},
    rewrite_pointwise(ts, k),
    Equal.cong(+Maybe<Token>, +Maybe<OutTok>, m => rewrite_at(m),
      tok_at(ts, k), Some{Comment{c}}, h))

# 3e. Every non-param token is rewritten to itself (never to `?`).
law non_param_verbatim:
  for t: Token
  for h: {is_param(t) == False{} : Bool}
  {rewrite_tok(t) == Verbatim{t} : OutTok}

def non_param_verbatim(t, h):
  match t:
    case Param{n}:
      absurd_tf({Placeholder{} == Verbatim{Param{n}} : OutTok}, h)
    case PgCast{x}:
      {==}
    case StringLit{x}:
      {==}
    case Comment{x}:
      {==}
    case Other{x}:
      {==}

# 3f. Inserting a non-param token anywhere never changes the binding list.
law non_param_not_bound:
  for a: +List<Token>
  for t: Token
  for b: +List<Token>
  for h: {is_param(t) == False{} : Bool}
  {extract_params(cat(a, t <> b)) == extract_params(cat(a, b)) : +List<String>}

def non_param_not_bound(a, t, b, h):
  match a:
    case Nil{}:
      match t:
        case Param{n}:
          absurd_tf({n <> extract_params(b) == extract_params(b) : +List<String>}, h)
        case PgCast{x}:
          {==}
        case StringLit{x}:
          {==}
        case Comment{x}:
          {==}
        case Other{x}:
          {==}
    case Con{Param{n}, rest}:
      Equal.cong(+List<String>, +List<String>, xs => n <> xs,
        extract_params(cat(rest, t <> b)),
        extract_params(cat(rest, b)),
        non_param_not_bound(rest, t, b, h))
    case Con{PgCast{x}, rest}:
      non_param_not_bound(rest, t, b, h)
    case Con{StringLit{x}, rest}:
      non_param_not_bound(rest, t, b, h)
    case Con{Comment{x}, rest}:
      non_param_not_bound(rest, t, b, h)
    case Con{Other{x}, rest}:
      non_param_not_bound(rest, t, b, h)

# Concrete witnesses (checked by evaluation)
# ------------------------------------------

# SELECT :a::int, ':b', /* :c */ :a
def example_ts() -> +List<Token>:
  [Other{"SELECT "}, Param{"a"}, PgCast{"::int"}, Other{", "},
   StringLit{"':b'"}, Other{", "}, Comment{"/* :c */"}, Other{" "},
   Param{"a"}]

law example_rewrite:
  {rewrite_mysql(example_ts()) ==
    [Verbatim{Other{"SELECT "}}, Placeholder{}, Verbatim{PgCast{"::int"}},
     Verbatim{Other{", "}}, Verbatim{StringLit{"':b'"}}, Verbatim{Other{", "}},
     Verbatim{Comment{"/* :c */"}}, Verbatim{Other{" "}}, Placeholder{}]
    : +List<OutTok>}

def example_rewrite():
  {==}

# The repeated `:a` is bound twice, in order; `::int`, `':b'`, `/* :c */`
# contribute nothing.
law example_extract:
  {extract_params(example_ts()) == ["a", "a"] : +List<String>}

def example_extract():
  {==}

law example_positions:
  {placeholder_positions(rewrite_mysql(example_ts()), 0n) == [1n, 8n] : +List<Nat>}

def example_positions():
  {==}
