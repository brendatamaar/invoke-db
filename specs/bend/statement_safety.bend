# B2 — Statement Safety (splitter + UPDATE/DELETE WHERE-guard)
# ============================================================
#
# Formal model of the `db-sql` statement splitter and the "UPDATE/DELETE
# without top-level WHERE" guard (PRD §SQL editor: "Konfirmasi sebelum
# menjalankan UPDATE/DELETE tanpa WHERE"; PLAN §3.B B2; PHASES V.4).
#
# The lexer (B1) has already folded quoted text, comments and dollar-quoted
# bodies into single opaque tokens. Their payload is arbitrary text, so a
# `StringLit{";"}` or a `Comment{"WHERE"}` carries a semicolon / the word
# WHERE as *data*, never as a `Semicolon{}` / `Keyword{KWhere{}}` token.
#
# Proven laws (zero holes, zero axioms, no @unsafe):
#
#   Splitter safety
#     split_count                  #statements == 1 + #Semicolon tokens
#     split_keeps_non_semicolon    a non-Semicolon token joins the current statement
#     split_count_non_semicolon    ... and never increases the statement count
#     split_string_no_split        StringLit{text}   never splits (any text, incl. ";")
#     split_comment_no_split       Comment{text}     never splits
#     split_dollar_no_split        DollarQuote{tag, body} never splits
#     split_lossless               re-joining statements with ';' gives the input back
#     split_semicolon_free         no produced statement contains a Semicolon token
#
#   Unsafe DML guard
#     where_complete               top-level Keyword(WHERE) at depth 0  ==> has WHERE
#     where_sound                  has WHERE ==> exists pre/post with
#                                  stmt == pre ++ [Keyword(WHERE)] ++ post, depth(pre) == 0
#     where_ignores_string/comment/dollar   opaque tokens never affect the verdict
#     where_ignores_nested         WHERE at paren depth > 0 is ignored
#     where_append                 compositional form of the scan
#     subquery_where_ignored       deleting a WHERE at depth > 0 never changes the verdict
#     guard_flags_missing_where    UPDATE/DELETE with no top-level WHERE ==> unsafe
#     guard_sound                  UPDATE/DELETE not flagged ==> a real top-level WHERE exists
#     guard_no_false_alarm         a real top-level WHERE exists ==> not flagged
#
# Rust contract (crates/db-sql): see the mapping table at the end of this file.

import Base

# ---------------------------------------------------------------------------
# Tokens
# ---------------------------------------------------------------------------

type Kw is Data:
  KSelect{}
  KInsert{}
  KUpdate{}
  KDelete{}
  KWhere{}
  KFrom{}
  KSet{}
  KWith{}
  KAnd{}
  KOtherKw{}

type Tok is Data:
  Keyword{kw: Kw}
  Ident{name: String}
  StringLit{text: String}
  Comment{text: String}
  DollarQuote{tag: String, body: String}
  Semicolon{}
  LParen{}
  RParen{}
  Other{text: String}

def app(xs: List<&2, Tok>, ys: List<&2, Tok>) -> List<&2, Tok>:
  match xs:
    case Nil{}:
      ys
    case Con{h, t}:
      h <> app(t, ys)

def is_semi(t: Tok) -> Bool:
  match t:
    case Semicolon{}:
      True{}
    case _:
      False{}

# ---------------------------------------------------------------------------
# Logical helpers
# ---------------------------------------------------------------------------

def bool_disc(b: Bool) -> Type:
  match b:
    case True{}:
      Unit
    case False{}:
      Empty

def bool_clash(e: {True{} == False{} : Bool}) -> Empty:
  %e : bool_disc(_)
  Unit{}

def nat_disc(n: Nat) -> Type:
  match n:
    case 0n:
      Unit
    case 1n+p:
      Empty

def nat_clash(-p: Nat, e: {0n == 1n+p : Nat}) -> Empty:
  %e : nat_disc(_)
  Unit{}

def empty_elim(-P: Type, x: Empty) -> P:
  match x:

def absurd_tf(-P: Type, e: {True{} == False{} : Bool}) -> P:
  empty_elim(P, bool_clash(e))

def absurd_ft(-P: Type, e: {False{} == True{} : Bool}) -> P:
  empty_elim(P, bool_clash(Equal.sym(Bool, False{}, True{}, e)))

def absurd_sz(-P: Type, -p: Nat, e: {1n+p == 0n : Nat}) -> P:
  empty_elim(P, nat_clash(p, Equal.sym(Nat, 1n+p, 0n, e)))

def absurd_zs(-P: Type, -p: Nat, e: {0n == 1n+p : Nat}) -> P:
  empty_elim(P, nat_clash(p, e))

# ---------------------------------------------------------------------------
# Generic Bool helpers (each proven once, by cases on the Bool)
# ---------------------------------------------------------------------------

def pick_false(-A: Type, b: Bool, -x: A, -y: A, h: {b == False{} : Bool}) ->
  {Bool.pick(A, b, x, y) == y : A}:
  match b:
    case True{}:
      absurd_tf({Bool.pick(A, True{}, x, y) == y : A}, h)
    case False{}:
      {==}

def or_true_r(a: Bool, -b: Bool, e: {b == True{} : Bool}) ->
  {Bool.or(a, b) == True{} : Bool}:
  match a:
    case True{}:
      {==}
    case False{}:
      e

def or_cong_assoc(a: Bool, -x: Bool, -b: Bool, -c: Bool, e: {x == Bool.or(b, c) : Bool}) ->
  {Bool.or(a, x) == Bool.or(Bool.or(a, b), c) : Bool}:
  match a:
    case True{}:
      {==}
    case False{}:
      e

# ---------------------------------------------------------------------------
# B2.1 — Statement splitter
# ---------------------------------------------------------------------------

# A non-empty list of statements: the current (first) one plus the rest.
type Stmts is Data:
  Stmts{first: List<&2, Tok>, rest: List<&2, List<&2, Tok>>}

def stmts_cut(r: Stmts) -> Stmts:
  match r:
    case Stmts{f, rs}:
      Stmts{Nil{}, f <> rs}

def stmts_push(t: Tok, r: Stmts) -> Stmts:
  match r:
    case Stmts{f, rs}:
      Stmts{t <> f, rs}

def stmts_to_list(r: Stmts) -> List<&2, List<&2, Tok>>:
  match r:
    case Stmts{f, rs}:
      f <> rs

def stmts_count(r: Stmts) -> Nat:
  match r:
    case Stmts{f, rs}:
      1n+List.length(&2, List<&2, Tok>, rs)

# One token of the right-to-left fold: only a real `Semicolon{}` ends a
# statement, every other token joins the current one.
def split_step(+t: Tok, +r: Stmts) -> Stmts:
  Bool.pick(Stmts, is_semi(t), stmts_cut(r), stmts_push(t, r))

def split_go(xs: List<&2, Tok>) -> Stmts:
  match xs:
    case Nil{}:
      Stmts{Nil{}, Nil{}}
    case Con{t, rest}:
      split_step(t, split_go(rest))

def split_statements(xs: List<&2, Tok>) -> List<&2, List<&2, Tok>>:
  stmts_to_list(split_go(xs))

def count_step(t: Tok, +n: Nat) -> Nat:
  Bool.pick(Nat, is_semi(t), 1n+n, n)

def count_semi(xs: List<&2, Tok>) -> Nat:
  match xs:
    case Nil{}:
      0n
    case Con{t, rest}:
      count_step(t, count_semi(rest))

def semi_free(xs: List<&2, Tok>) -> Bool:
  match xs:
    case Nil{}:
      True{}
    case Con{t, rest}:
      Bool.and(Bool.not(is_semi(t)), semi_free(rest))

def all_semi_free(xss: List<&2, List<&2, Tok>>) -> Bool:
  match xss:
    case Nil{}:
      True{}
    case Con{s, rest}:
      Bool.and(semi_free(s), all_semi_free(rest))

def stmts_semi_free(r: Stmts) -> Bool:
  all_semi_free(stmts_to_list(r))

# Re-join statements with a `;` between consecutive statements.
def unsplit_go(rs: List<&2, List<&2, Tok>>, f: List<&2, Tok>) -> List<&2, Tok>:
  match rs:
    case Nil{}:
      f
    case Con{g, gs}:
      app(f, Semicolon{} <> unsplit_go(gs, g))

def unsplit(r: Stmts) -> List<&2, Tok>:
  match r:
    case Stmts{f, rs}:
      unsplit_go(rs, f)

# --- inversion ---------------------------------------------------------------

law is_semi_inv:
  for t: Tok
  for e: {is_semi(t) == True{} : Bool}
  {Semicolon{} == t : Tok}

def is_semi_inv(t, e):
  match t:
    case Keyword{k}:
      absurd_ft({Semicolon{} == Keyword{k} : Tok}, e)
    case Ident{n}:
      absurd_ft({Semicolon{} == Ident{n} : Tok}, e)
    case StringLit{x}:
      absurd_ft({Semicolon{} == StringLit{x} : Tok}, e)
    case Comment{x}:
      absurd_ft({Semicolon{} == Comment{x} : Tok}, e)
    case DollarQuote{g, x}:
      absurd_ft({Semicolon{} == DollarQuote{g, x} : Tok}, e)
    case Semicolon{}:
      {==}
    case LParen{}:
      absurd_ft({Semicolon{} == LParen{} : Tok}, e)
    case RParen{}:
      absurd_ft({Semicolon{} == RParen{} : Tok}, e)
    case Other{x}:
      absurd_ft({Semicolon{} == Other{x} : Tok}, e)

# --- statement count -----------------------------------------------------------

law stmts_count_cut:
  for r: Stmts
  {1n+stmts_count(r) == stmts_count(stmts_cut(r)) : Nat}

def stmts_count_cut(r):
  match r:
    case Stmts{f, rs}:
      {==}

law stmts_count_push:
  for t: Tok
  for r: Stmts
  {stmts_count(r) == stmts_count(stmts_push(t, r)) : Nat}

def stmts_count_push(t, r):
  match r:
    case Stmts{f, rs}:
      {==}

law stmts_list_length:
  for r: Stmts
  {stmts_count(r) == List.length(&2, List<&2, Tok>, stmts_to_list(r)) : Nat}

def stmts_list_length(r):
  match r:
    case Stmts{f, rs}:
      {==}

def split_count_step(b: Bool, +t: Tok, +r: Stmts, -c: Nat,
  ih: {stmts_count(r) == 1n+c : Nat}) ->
  {stmts_count(Bool.pick(Stmts, b, stmts_cut(r), stmts_push(t, r)))
    == 1n+Bool.pick(Nat, b, 1n+c, c) : Nat}:
  match b:
    case True{}:
      %stmts_count_cut(r) : {_ == 1n+1n+c : Nat}
      %ih : {1n+stmts_count(r) == 1n+_ : Nat}
      {==}
    case False{}:
      %stmts_count_push(t, r) : {_ == 1n+c : Nat}
      ih

law split_count_go:
  for +xs: List<&2, Tok>
  {stmts_count(split_go(xs)) == 1n+count_semi(xs) : Nat}

def split_count_go(xs):
  match xs:
    case Nil{}:
      {==}
    case Con{t, rest}:
      split_count_step(is_semi(t), t, split_go(rest), count_semi(rest), split_count_go(rest))

# THEOREM: number of statements == 1 + number of real Semicolon tokens.
law split_count:
  for +xs: List<&2, Tok>
  {List.length(&2, List<&2, Tok>, split_statements(xs)) == 1n+count_semi(xs) : Nat}

def split_count(xs):
  %stmts_list_length(split_go(xs)) : {_ == 1n+count_semi(xs) : Nat}
  split_count_go(xs)

# THEOREM: any token that is not a Semicolon stays in the current statement.
law split_keeps_non_semicolon:
  for +t: Tok
  for h: {is_semi(t) == False{} : Bool}
  for +xs: List<&2, Tok>
  {split_go(t <> xs) == stmts_push(t, split_go(xs)) : Stmts}

def split_keeps_non_semicolon(t, h, xs):
  pick_false(Stmts, is_semi(t), stmts_cut(split_go(xs)), stmts_push(t, split_go(xs)), h)

# THEOREM: a non-Semicolon token never increases the statement count.
law split_count_non_semicolon:
  for +t: Tok
  for h: {is_semi(t) == False{} : Bool}
  for +xs: List<&2, Tok>
  {List.length(&2, List<&2, Tok>, split_statements(t <> xs))
    == List.length(&2, List<&2, Tok>, split_statements(xs)) : Nat}

def split_count_non_semicolon(t, h, xs):
  %stmts_list_length(split_go(t <> xs)) :
    {_ == List.length(&2, List<&2, Tok>, split_statements(xs)) : Nat}
  %stmts_list_length(split_go(xs)) : {stmts_count(split_go(t <> xs)) == _ : Nat}
  Equal.trans(Nat, stmts_count(split_go(t <> xs)), stmts_count(stmts_push(t, split_go(xs))),
    stmts_count(split_go(xs)),
    Equal.cong(Stmts, Nat, r => stmts_count(r), split_go(t <> xs), stmts_push(t, split_go(xs)),
      split_keeps_non_semicolon(t, h, xs)),
    Equal.sym(Nat, stmts_count(split_go(xs)), stmts_count(stmts_push(t, split_go(xs))),
      stmts_count_push(t, split_go(xs))))

# THEOREM (instances): semicolons wrapped in a string literal, a comment or a
# dollar-quoted body never split a statement, whatever their text is.
law split_string_no_split:
  for text: String
  for +xs: List<&2, Tok>
  {split_go(StringLit{text} <> xs) == stmts_push(StringLit{text}, split_go(xs)) : Stmts}

def split_string_no_split(text, xs):
  {==}

law split_comment_no_split:
  for text: String
  for +xs: List<&2, Tok>
  {split_go(Comment{text} <> xs) == stmts_push(Comment{text}, split_go(xs)) : Stmts}

def split_comment_no_split(text, xs):
  {==}

law split_dollar_no_split:
  for tag: String
  for body: String
  for +xs: List<&2, Tok>
  {split_go(DollarQuote{tag, body} <> xs)
    == stmts_push(DollarQuote{tag, body}, split_go(xs)) : Stmts}

def split_dollar_no_split(tag, body, xs):
  {==}

# --- lossless --------------------------------------------------------------

law unsplit_cut:
  for r: Stmts
  {Semicolon{} <> unsplit(r) == unsplit(stmts_cut(r)) : List<&2, Tok>}

def unsplit_cut(r):
  match r:
    case Stmts{f, rs}:
      {==}

def unsplit_push_go(t: Tok, rs: List<&2, List<&2, Tok>>, f: List<&2, Tok>) ->
  {t <> unsplit_go(rs, f) == unsplit_go(rs, t <> f) : List<&2, Tok>}:
  match rs:
    case Nil{}:
      {==}
    case Con{g, gs}:
      {==}

law unsplit_push:
  for t: Tok
  for r: Stmts
  {t <> unsplit(r) == unsplit(stmts_push(t, r)) : List<&2, Tok>}

def unsplit_push(t, r):
  match r:
    case Stmts{f, rs}:
      unsplit_push_go(t, rs, f)

def lossless_step(b: Bool, +t: Tok, +g: Stmts, -rest: List<&2, Tok>,
  eb: {is_semi(t) == b : Bool}, ih: {unsplit(g) == rest : List<&2, Tok>}) ->
  {unsplit(Bool.pick(Stmts, b, stmts_cut(g), stmts_push(t, g))) == t <> rest : List<&2, Tok>}:
  match b:
    case True{}:
      %unsplit_cut(g) : {_ == t <> rest : List<&2, Tok>}
      %ih : {Semicolon{} <> unsplit(g) == t <> _ : List<&2, Tok>}
      %is_semi_inv(t, eb) : {Semicolon{} <> unsplit(g) == _ <> unsplit(g) : List<&2, Tok>}
      {==}
    case False{}:
      %unsplit_push(t, g) : {_ == t <> rest : List<&2, Tok>}
      %ih : {t <> unsplit(g) == t <> _ : List<&2, Tok>}
      {==}

# THEOREM: joining the statements back with ';' reproduces the token stream.
law split_lossless:
  for +xs: List<&2, Tok>
  {unsplit(split_go(xs)) == xs : List<&2, Tok>}

def split_lossless(xs):
  match xs:
    case Nil{}:
      {==}
    case Con{t, rest}:
      lossless_step(is_semi(t), t, split_go(rest), rest, {==}, split_lossless(rest))

# --- no statement contains a Semicolon ------------------------------------

law semi_free_cut:
  for r: Stmts
  {stmts_semi_free(r) == stmts_semi_free(stmts_cut(r)) : Bool}

def semi_free_cut(r):
  match r:
    case Stmts{f, rs}:
      {==}

def semi_free_push_go(+t: Tok, f: List<&2, Tok>, rs: List<&2, List<&2, Tok>>,
  h: {is_semi(t) == False{} : Bool}) ->
  {Bool.and(semi_free(f), all_semi_free(rs))
    == Bool.and(Bool.and(Bool.not(is_semi(t)), semi_free(f)), all_semi_free(rs)) : Bool}:
  %Equal.sym(Bool, is_semi(t), False{}, h) : {Bool.and(semi_free(f), all_semi_free(rs))
    == Bool.and(Bool.and(Bool.not(_), semi_free(f)), all_semi_free(rs)) : Bool}
  {==}

def semi_free_step(b: Bool, +t: Tok, +g: Stmts, eb: {is_semi(t) == b : Bool},
  ih: {stmts_semi_free(g) == True{} : Bool}) ->
  {stmts_semi_free(Bool.pick(Stmts, b, stmts_cut(g), stmts_push(t, g))) == True{} : Bool}:
  match b:
    case True{}:
      %semi_free_cut(g) : {_ == True{} : Bool}
      ih
    case False{}:
      match g:
        case Stmts{f, rs}:
          %semi_free_push_go(t, f, rs, eb) : {_ == True{} : Bool}
          ih

law split_semicolon_free_go:
  for +xs: List<&2, Tok>
  {stmts_semi_free(split_go(xs)) == True{} : Bool}

def split_semicolon_free_go(xs):
  match xs:
    case Nil{}:
      {==}
    case Con{t, rest}:
      semi_free_step(is_semi(t), t, split_go(rest), {==}, split_semicolon_free_go(rest))

# THEOREM: no produced statement contains a Semicolon token.
law split_semicolon_free:
  for +xs: List<&2, Tok>
  {all_semi_free(split_statements(xs)) == True{} : Bool}

def split_semicolon_free(xs):
  split_semicolon_free_go(xs)

# ---------------------------------------------------------------------------
# B2.2 — Top-level WHERE detection and the unsafe-DML guard
# ---------------------------------------------------------------------------

def dec(n: Nat) -> Nat:
  match n:
    case 0n:
      0n
    case 1n+p:
      p

def is_zero(n: Nat) -> Bool:
  match n:
    case 0n:
      True{}
    case 1n+p:
      False{}

def WHERE() -> Tok:
  Keyword{KWhere{}}

def is_where(t: Tok) -> Bool:
  match t:
    case Keyword{KWhere{}}:
      True{}
    case _:
      False{}

# Parenthesis depth change of one token (saturating at 0 on ')').
def depth_step(t: Tok, +d: Nat) -> Nat:
  match t:
    case LParen{}:
      1n+d
    case RParen{}:
      dec(d)
    case _:
      d

# A token "hits" iff it is the WHERE keyword and we are at depth 0.
def top_hit(+t: Tok, +d: Nat) -> Bool:
  Bool.and(is_where(t), is_zero(d))

def depth_after(xs: List<&2, Tok>, +d: Nat) -> Nat:
  match xs:
    case Nil{}:
      d
    case Con{t, rest}:
      depth_after(rest, depth_step(t, d))

# The scanner: True iff a `Keyword{KWhere{}}` token is met at depth 0.
def where_go(xs: List<&2, Tok>, +d: Nat) -> Bool:
  match xs:
    case Nil{}:
      False{}
    case Con{+t, rest}:
      Bool.or(top_hit(t, d), where_go(rest, depth_step(t, d)))

def has_top_level_where(stmt: List<&2, Tok>) -> Bool:
  where_go(stmt, 0n)

# Statement kind: the first token that is not a comment decides.
def is_write_dml(xs: List<&2, Tok>) -> Bool:
  match xs:
    case Nil{}:
      False{}
    case Con{Comment{c}, rest}:
      is_write_dml(rest)
    case Con{Keyword{KUpdate{}}, rest}:
      True{}
    case Con{Keyword{KDelete{}}, rest}:
      True{}
    case Con{t, rest}:
      False{}

def is_unsafe_dml(+stmt: List<&2, Tok>) -> Bool:
  Bool.and(is_write_dml(stmt), Bool.not(has_top_level_where(stmt)))

# --- completeness ------------------------------------------------------------

law where_complete:
  for +pre: List<&2, Tok>
  for +post: List<&2, Tok>
  for +d: Nat
  for h: {depth_after(pre, d) == 0n : Nat}
  {where_go(app(pre, WHERE() <> post), d) == True{} : Bool}

def where_complete(pre, post, d, h):
  match pre:
    case Nil{}:
      match d:
        case 0n:
          {==}
        case 1n+p:
          absurd_sz({where_go(WHERE() <> post, 1n+p) == True{} : Bool}, p, h)
    case Con{t, rest}:
      or_true_r(top_hit(t, d), where_go(app(rest, WHERE() <> post), depth_step(t, d)),
        where_complete(rest, post, depth_step(t, d), h))

# --- soundness ---------------------------------------------------------------

# "xs has a Keyword(WHERE) token whose prefix has parenthesis depth 0
#  (starting from depth d)".
def TopWhere(xs: List<&2, Tok>, d: Nat) -> Type:
  &pre: List<&2, Tok> -> &post: List<&2, Tok> ->
    {xs == app(pre, WHERE() <> post) : List<&2, Tok>} & {depth_after(pre, d) == 0n : Nat}

def HitInv(t: Tok, d: Nat) -> Type:
  {t == WHERE() : Tok} & {d == 0n : Nat}

law top_hit_inv:
  for +t: Tok
  for +d: Nat
  for e: {top_hit(t, d) == True{} : Bool}
  HitInv(t, d)

def top_hit_inv(t, d, e):
  match t:
    case Keyword{k}:
      match k:
        case KWhere{}:
          match d:
            case 0n:
              ({==}, {==})
            case 1n+p:
              absurd_ft(HitInv(WHERE(), 1n+p), e)
        case KSelect{}:
          absurd_ft(HitInv(Keyword{KSelect{}}, d), e)
        case KInsert{}:
          absurd_ft(HitInv(Keyword{KInsert{}}, d), e)
        case KUpdate{}:
          absurd_ft(HitInv(Keyword{KUpdate{}}, d), e)
        case KDelete{}:
          absurd_ft(HitInv(Keyword{KDelete{}}, d), e)
        case KFrom{}:
          absurd_ft(HitInv(Keyword{KFrom{}}, d), e)
        case KSet{}:
          absurd_ft(HitInv(Keyword{KSet{}}, d), e)
        case KWith{}:
          absurd_ft(HitInv(Keyword{KWith{}}, d), e)
        case KAnd{}:
          absurd_ft(HitInv(Keyword{KAnd{}}, d), e)
        case KOtherKw{}:
          absurd_ft(HitInv(Keyword{KOtherKw{}}, d), e)
    case Ident{n}:
      absurd_ft(HitInv(Ident{n}, d), e)
    case StringLit{x}:
      absurd_ft(HitInv(StringLit{x}, d), e)
    case Comment{x}:
      absurd_ft(HitInv(Comment{x}, d), e)
    case DollarQuote{g, x}:
      absurd_ft(HitInv(DollarQuote{g, x}, d), e)
    case Semicolon{}:
      absurd_ft(HitInv(Semicolon{}, d), e)
    case LParen{}:
      absurd_ft(HitInv(LParen{}, d), e)
    case RParen{}:
      absurd_ft(HitInv(RParen{}, d), e)
    case Other{x}:
      absurd_ft(HitInv(Other{x}, d), e)

def top_hit_witness(t: Tok, +rest: List<&2, Tok>, -d: Nat, p: HitInv(t, d)) ->
  TopWhere(t <> rest, d):
  match p:
    case (et, ed):
      (Nil{}, (rest,
        (Equal.cong(Tok, List<&2, Tok>, x => x <> rest, t, WHERE(), et), ed)))

# Extends a witness for `rest` (at depth d2) to one for `t <> rest` (at depth d).
def top_where_cons(+t: Tok, -rest: List<&2, Tok>, -d: Nat, -d2: Nat,
  step: @pre: List<&2, Tok> -> {depth_after(t <> pre, d) == depth_after(pre, d2) : Nat},
  w: TopWhere(rest, d2)) -> TopWhere(t <> rest, d):
  match w:
    case (+pre, w2):
      match w2:
        case (+post, prf):
          match prf:
            case (e1, e2):
              (t <> pre, (post,
                (Equal.cong(List<&2, Tok>, List<&2, Tok>, ys => t <> ys, rest,
                   app(pre, WHERE() <> post), e1),
                 Equal.trans(Nat, depth_after(t <> pre, d), depth_after(pre, d2), 0n,
                   step(pre), e2))))

def sound_step(+t: Tok, +rest: List<&2, Tok>, +d: Nat, b: Bool,
  eb: {top_hit(t, d) == b : Bool},
  h: {Bool.or(b, where_go(rest, depth_step(t, d))) == True{} : Bool},
  ih: {where_go(rest, depth_step(t, d)) == True{} : Bool} -> TopWhere(rest, depth_step(t, d))) ->
  TopWhere(t <> rest, d):
  match b:
    case True{}:
      top_hit_witness(t, rest, d, top_hit_inv(t, d, eb))
    case False{}:
      top_where_cons(t, rest, d, depth_step(t, d), pre => {==}, ih(h))

law where_sound:
  for +xs: List<&2, Tok>
  for +d: Nat
  for h: {where_go(xs, d) == True{} : Bool}
  TopWhere(xs, d)

def where_sound(xs, d, h):
  match xs:
    case Nil{}:
      absurd_ft(TopWhere(Nil{}, d), h)
    case Con{t, rest}:
      sound_step(t, rest, d, top_hit(t, d), {==}, h,
        hw => where_sound(rest, depth_step(t, d), hw))

# Top-level (depth 0) forms: has_top_level_where(stmt) == True  <==>  TopWhere(stmt, 0n).
law has_where_complete:
  for +pre: List<&2, Tok>
  for +post: List<&2, Tok>
  for h: {depth_after(pre, 0n) == 0n : Nat}
  {has_top_level_where(app(pre, WHERE() <> post)) == True{} : Bool}

def has_where_complete(pre, post, h):
  where_complete(pre, post, 0n, h)

law has_where_sound:
  for +stmt: List<&2, Tok>
  for h: {has_top_level_where(stmt) == True{} : Bool}
  TopWhere(stmt, 0n)

def has_where_sound(stmt, h):
  where_sound(stmt, 0n, h)

# --- immunity ----------------------------------------------------------------

law where_ignores_string:
  for text: String
  for +xs: List<&2, Tok>
  for +d: Nat
  {where_go(StringLit{text} <> xs, d) == where_go(xs, d) : Bool}

def where_ignores_string(text, xs, d):
  {==}

law where_ignores_comment:
  for text: String
  for +xs: List<&2, Tok>
  for +d: Nat
  {where_go(Comment{text} <> xs, d) == where_go(xs, d) : Bool}

def where_ignores_comment(text, xs, d):
  {==}

law where_ignores_dollar:
  for tag: String
  for body: String
  for +xs: List<&2, Tok>
  for +d: Nat
  {where_go(DollarQuote{tag, body} <> xs, d) == where_go(xs, d) : Bool}

def where_ignores_dollar(tag, body, xs, d):
  {==}

law where_ignores_nested:
  for +xs: List<&2, Tok>
  for +p: Nat
  {where_go(WHERE() <> xs, 1n+p) == where_go(xs, 1n+p) : Bool}

def where_ignores_nested(xs, p):
  {==}

law where_append:
  for +pre: List<&2, Tok>
  for +ys: List<&2, Tok>
  for +d: Nat
  {where_go(app(pre, ys), d) == Bool.or(where_go(pre, d), where_go(ys, depth_after(pre, d))) : Bool}

def where_append(pre, ys, d):
  match pre:
    case Nil{}:
      {==}
    case Con{t, rest}:
      or_cong_assoc(top_hit(t, d), where_go(app(rest, ys), depth_step(t, d)),
        where_go(rest, depth_step(t, d)), where_go(ys, depth_after(rest, depth_step(t, d))),
        where_append(rest, ys, depth_step(t, d)))

def where_nested_at(+post: List<&2, Tok>, +e: Nat, -p: Nat, h: {e == 1n+p : Nat}) ->
  {where_go(WHERE() <> post, e) == where_go(post, e) : Bool}:
  match e:
    case 0n:
      absurd_zs({where_go(WHERE() <> post, 0n) == where_go(post, 0n) : Bool}, p, h)
    case 1n+q:
      {==}

# THEOREM: a WHERE inside a parenthesised subquery (depth > 0) can be deleted
# without changing the verdict, i.e. it never counts as the statement's WHERE.
law subquery_where_ignored:
  for +pre: List<&2, Tok>
  for +post: List<&2, Tok>
  for -p: Nat
  for h: {depth_after(pre, 0n) == 1n+p : Nat}
  {where_go(app(pre, WHERE() <> post), 0n) == where_go(app(pre, post), 0n) : Bool}

def subquery_where_ignored(pre, post, p, h):
  Equal.trans(Bool,
    where_go(app(pre, WHERE() <> post), 0n),
    Bool.or(where_go(pre, 0n), where_go(WHERE() <> post, depth_after(pre, 0n))),
    where_go(app(pre, post), 0n),
    where_append(pre, WHERE() <> post, 0n),
    Equal.trans(Bool,
      Bool.or(where_go(pre, 0n), where_go(WHERE() <> post, depth_after(pre, 0n))),
      Bool.or(where_go(pre, 0n), where_go(post, depth_after(pre, 0n))),
      where_go(app(pre, post), 0n),
      Equal.cong(Bool, Bool, z => Bool.or(where_go(pre, 0n), z),
        where_go(WHERE() <> post, depth_after(pre, 0n)),
        where_go(post, depth_after(pre, 0n)),
        where_nested_at(post, depth_after(pre, 0n), p, h)),
      Equal.sym(Bool, where_go(app(pre, post), 0n),
        Bool.or(where_go(pre, 0n), where_go(post, depth_after(pre, 0n))),
        where_append(pre, post, 0n))))

# --- the guard ---------------------------------------------------------------

def and_not_ft(a: Bool, b: Bool, ha: {a == True{} : Bool}, hb: {b == False{} : Bool}) ->
  {Bool.and(a, Bool.not(b)) == True{} : Bool}:
  match a b:
    case True{} False{}:
      {==}
    case True{} True{}:
      absurd_tf({Bool.and(True{}, Bool.not(True{})) == True{} : Bool}, hb)
    case False{} _:
      absurd_ft({Bool.and(False{}, Bool.not(b)) == True{} : Bool}, ha)

def and_not_true(a: Bool, b: Bool, hb: {b == True{} : Bool}) ->
  {Bool.and(a, Bool.not(b)) == False{} : Bool}:
  match a b:
    case True{} True{}:
      {==}
    case False{} True{}:
      {==}
    case _ False{}:
      absurd_ft({Bool.and(a, Bool.not(False{})) == False{} : Bool}, hb)

def guard_pass_where(a: Bool, b: Bool, ha: {a == True{} : Bool},
  h: {Bool.and(a, Bool.not(b)) == False{} : Bool}) -> {b == True{} : Bool}:
  match a b:
    case True{} True{}:
      {==}
    case True{} False{}:
      absurd_tf({False{} == True{} : Bool}, h)
    case False{} _:
      absurd_ft({b == True{} : Bool}, ha)

# THEOREM: an UPDATE/DELETE with no top-level WHERE is flagged unsafe.
law guard_flags_missing_where:
  for +stmt: List<&2, Tok>
  for hd: {is_write_dml(stmt) == True{} : Bool}
  for hw: {has_top_level_where(stmt) == False{} : Bool}
  {is_unsafe_dml(stmt) == True{} : Bool}

def guard_flags_missing_where(stmt, hd, hw):
  and_not_ft(is_write_dml(stmt), has_top_level_where(stmt), hd, hw)

# THEOREM (safety): if an UPDATE/DELETE is NOT flagged, then it really has a
# Keyword(WHERE) token at parenthesis depth 0 (so never a WHERE that lives in a
# string, comment, dollar-quote or subquery).
law guard_sound:
  for +stmt: List<&2, Tok>
  for hd: {is_write_dml(stmt) == True{} : Bool}
  for hs: {is_unsafe_dml(stmt) == False{} : Bool}
  TopWhere(stmt, 0n)

def guard_sound(stmt, hd, hs):
  where_sound(stmt, 0n,
    guard_pass_where(is_write_dml(stmt), has_top_level_where(stmt), hd, hs))

# THEOREM: a statement with a real top-level WHERE is never flagged.
law guard_no_false_alarm:
  for +pre: List<&2, Tok>
  for +post: List<&2, Tok>
  for h: {depth_after(pre, 0n) == 0n : Nat}
  {is_unsafe_dml(app(pre, WHERE() <> post)) == False{} : Bool}

def guard_no_false_alarm(pre, post, h):
  and_not_true(is_write_dml(app(pre, WHERE() <> post)),
    has_top_level_where(app(pre, WHERE() <> post)),
    where_complete(pre, post, 0n, h))

# ---------------------------------------------------------------------------
# Concrete witnesses (checked by evaluation)
# ---------------------------------------------------------------------------

# DELETE FROM t WHERE note = ';' ; UPDATE t SET a = 'WHERE' -- WHERE
def ex_script() -> List<&2, Tok>:
  [Keyword{KDelete{}}, Keyword{KFrom{}}, Ident{"t"}, Keyword{KWhere{}}, Ident{"note"},
   Other{"="}, StringLit{";"}, Semicolon{},
   Keyword{KUpdate{}}, Ident{"t"}, Keyword{KSet{}}, Ident{"a"}, Other{"="},
   StringLit{"WHERE"}, Comment{"WHERE"}]

law ex_two_statements:
  {List.length(&2, List<&2, Tok>, split_statements(ex_script())) == 2n : Nat}

def ex_two_statements():
  {==}

# DELETE FROM t WHERE id IN (SELECT id FROM u WHERE x)  -> safe
law ex_delete_with_where_safe:
  {is_unsafe_dml([Keyword{KDelete{}}, Keyword{KFrom{}}, Ident{"t"}, Keyword{KWhere{}},
    Ident{"id"}, Other{"IN"}, LParen{}, Keyword{KSelect{}}, Ident{"id"}, Keyword{KFrom{}},
    Ident{"u"}, Keyword{KWhere{}}, Ident{"x"}, RParen{}]) == False{} : Bool}

def ex_delete_with_where_safe():
  {==}

# UPDATE t SET a = (SELECT b FROM u WHERE c) -- WHERE   -> unsafe
law ex_update_subquery_where_unsafe:
  {is_unsafe_dml([Keyword{KUpdate{}}, Ident{"t"}, Keyword{KSet{}}, Ident{"a"}, Other{"="},
    LParen{}, Keyword{KSelect{}}, Ident{"b"}, Keyword{KFrom{}}, Ident{"u"},
    Keyword{KWhere{}}, Ident{"c"}, RParen{}, Comment{"WHERE"}]) == True{} : Bool}

def ex_update_subquery_where_unsafe():
  {==}

# /* c */ DELETE FROM t WHERE ... with a string 'WHERE'  -> unsafe without real WHERE
law ex_delete_string_where_unsafe:
  {is_unsafe_dml([Comment{"c"}, Keyword{KDelete{}}, Keyword{KFrom{}}, Ident{"t"},
    StringLit{"WHERE"}, DollarQuote{"x", "WHERE"}]) == True{} : Bool}

def ex_delete_string_where_unsafe():
  {==}

# ---------------------------------------------------------------------------
# Contract mapping -> Rust crates/db-sql (1-to-1)
# ---------------------------------------------------------------------------
#   Bend                          Rust (crates/db-sql)
#   Tok / Kw                      token::{TokenKind, Keyword} (Keyword::{Update,Delete,Where,..})
#   split_statements(xs)          splitter::split_statements(&[Token]) -> Vec<Range<usize>>
#   Stmts / stmts_cut / push      splitter internal accumulator (current stmt + done)
#   unsplit                       test oracle: join statements with ';'
#   depth_after(xs, d)            guard::paren_depth (saturating_sub on ')')
#   where_go / has_top_level_where guard::has_top_level_where(&[Token]) -> bool
#   is_write_dml                  guard::is_write_dml (first non-comment keyword)
#   is_unsafe_dml                 guard::is_unsafe_dml -> triggers confirm dialog
#   laws split_* / where_* / guard_*  proptest properties in crates/db-sql/tests
