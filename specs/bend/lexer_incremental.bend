# B1 — Incremental (per-line) SQL lexer
# =====================================
#
# Formal model of the `db-sql` line lexer used by the editor (PRD: "Lexer:
# tokenisasi ulang per baris menghasilkan token yang sama dengan tokenisasi
# penuh"; PLAN §3.B B1; PHASES V.4).
#
# A document is a list of lines; a line is a list of characters. Lexing a line
# starts from the state the previous line ended in:
#
#   St = Normal | InBlockComment(depth) | InSingleQuote | InDollarQuote(tag)
#
# and produces that line's tokens plus its end-of-line state (an `Entry`).
# The editor caches one Entry per line. After an edit, `relex_from(k, ..)`:
#   1. reuses the cached entries of lines < k verbatim,
#   2. re-lexes line k (from the cached end state of line k-1),
#   3. keeps re-lexing following lines only until a freshly computed
#      end-of-line state equals the cached end state of the same line,
#   4. then reuses the cached tail verbatim (early cutoff).
#
# Proven laws (zero holes, zero axioms, no @unsafe):
#
#   st_eq_sound          st_eq(a, b) == True  ==>  a == b
#                        (all four state constructors: depth, tag compared)
#   scan_ok              re-scanning a line against ANY cached entry `c` whose
#                        tail is the lexing of the rest from end(c) gives exactly
#                        the full lexing
#   relex_lines_correct  THE B1 LAW, per-line form:
#                        relex_from(k, set_line(old, k, line), lex_lines(old))
#                          == lex_lines(set_line(old, k, line))
#   relex_correct        THE B1 LAW, token form:
#                        flatten(relex_from(k, edited, cache)) == lex_full(edited)
#   relex_edit_correct   generalisation to block edits (insert/delete/replace of
#                        several lines with a spliced cache, as the Rust editor
#                        does on Enter/Backspace/paste)

import Base

# ---------------------------------------------------------------------------
# Characters, tokens, states
# ---------------------------------------------------------------------------

# `CIdent{code}` is any identifier character (letter, digit, `_`); its code
# distinguishes dollar-quote tags.
type Ch is Data:
  CSlash{}
  CStar{}
  CDash{}
  CQuote{}
  CDollar{}
  CSemi{}
  CLParen{}
  CRParen{}
  CSpace{}
  CIdent{code: Nat}
  COther{}

# Tokens are per line: a comment / string / dollar-quoted body that spans
# several lines yields one fragment token on each line it touches.
type Tok is Data:
  TWord{chars: List<&2, Nat>}
  TComment{}
  TString{}
  TDollar{}
  TSemi{}
  TLParen{}
  TRParen{}
  TOther{}

# End-of-line lexer state (the only thing carried across a line break).
type St is Data:
  Normal{}
  InBlockComment{depth: Nat}
  InSingleQuote{}
  InDollarQuote{tag: List<&2, Nat>}

# Intra-line machine mode (pending lookahead is a mode, so the machine reads
# one character at a time).
type Mode is Data:
  MNormal{}
  MWord{acc: List<&2, Nat>}
  MSlash{}
  MDash{}
  MLineComment{}
  MBlock{depth: Nat}
  MBlockStar{depth: Nat}
  MBlockSlash{depth: Nat}
  MSQ{}
  MSQQuote{}
  MTag{acc: List<&2, Nat>}
  MDollar{tag: List<&2, Nat>}
  MDClose{tag: List<&2, Nat>, acc: List<&2, Nat>}

type Step is Data:
  Step{toks: List<&2, Tok>, mode: Mode}

# Cached per-line result: the line's tokens and its end-of-line state.
type Entry is Data:
  Entry{toks: List<&2, Tok>, end: St}

# ---------------------------------------------------------------------------
# Small list utilities
# ---------------------------------------------------------------------------

def tapp(xs: List<&2, Tok>, ys: List<&2, Tok>) -> List<&2, Tok>:
  match xs:
    case Nil{}:
      ys
    case Con{h, t}:
      h <> tapp(t, ys)

def nrev_go(xs: List<&2, Nat>, acc: List<&2, Nat>) -> List<&2, Nat>:
  match xs:
    case Nil{}:
      acc
    case Con{h, t}:
      nrev_go(t, h <> acc)

def word_tok(acc: List<&2, Nat>) -> List<&2, Tok>:
  match acc:
    case Nil{}:
      Nil{}
    case Con{h, t}:
      [TWord{nrev_go(h <> t, Nil{})}]

def step_toks(s: Step) -> List<&2, Tok>:
  match s:
    case Step{ts, m}:
      ts

def step_mode(s: Step) -> Mode:
  match s:
    case Step{ts, m}:
      m

def step_prefix(ts: List<&2, Tok>, s: Step) -> Step:
  match s:
    case Step{us, m}:
      Step{tapp(ts, us), m}

def entry_toks(e: Entry) -> List<&2, Tok>:
  match e:
    case Entry{ts, s}:
      ts

def entry_end(e: Entry) -> St:
  match e:
    case Entry{ts, s}:
      s

# ---------------------------------------------------------------------------
# Decidable state equality
# ---------------------------------------------------------------------------

def nat_eq(a: Nat, b: Nat) -> Bool:
  match a b:
    case 0n 0n:
      True{}
    case 0n 1n+q:
      False{}
    case 1n+p 0n:
      False{}
    case 1n+p 1n+q:
      nat_eq(p, q)

def nats_eq(xs: List<&2, Nat>, ys: List<&2, Nat>) -> Bool:
  match xs ys:
    case Nil{} Nil{}:
      True{}
    case Nil{} Con{y, ys2}:
      False{}
    case Con{x, xs2} Nil{}:
      False{}
    case Con{x, xs2} Con{y, ys2}:
      Bool.and(nat_eq(x, y), nats_eq(xs2, ys2))

def st_eq(a: St, b: St) -> Bool:
  match a b:
    case Normal{} Normal{}:
      True{}
    case InBlockComment{x} InBlockComment{y}:
      nat_eq(x, y)
    case InSingleQuote{} InSingleQuote{}:
      True{}
    case InDollarQuote{t} InDollarQuote{u}:
      nats_eq(t, u)
    case _ _:
      False{}

# ---------------------------------------------------------------------------
# The line lexer
# ---------------------------------------------------------------------------

# One character in plain SQL.
def step_normal(c: Ch) -> Step:
  match c:
    case CSlash{}:
      Step{Nil{}, MSlash{}}
    case CDash{}:
      Step{Nil{}, MDash{}}
    case CQuote{}:
      Step{[TString{}], MSQ{}}
    case CDollar{}:
      Step{Nil{}, MTag{Nil{}}}
    case CIdent{n}:
      Step{Nil{}, MWord{[n]}}
    case CSemi{}:
      Step{[TSemi{}], MNormal{}}
    case CLParen{}:
      Step{[TLParen{}], MNormal{}}
    case CRParen{}:
      Step{[TRParen{}], MNormal{}}
    case CSpace{}:
      Step{Nil{}, MNormal{}}
    case CStar{}:
      Step{[TOther{}], MNormal{}}
    case COther{}:
      Step{[TOther{}], MNormal{}}

# `*/` inside a block comment of depth d.
def close_block(d: Nat) -> Mode:
  match d:
    case 0n:
      MNormal{}
    case 1n+p:
      match p:
        case 0n:
          MNormal{}
        case 1n+q:
          MBlock{p}

# `$tag$` closes a dollar quote only when the candidate tag equals the opener.
def dollar_close(hit: Bool, tag: List<&2, Nat>) -> Mode:
  match hit:
    case True{}:
      MNormal{}
    case False{}:
      MDClose{tag, Nil{}}

def step(m: Mode, c: Ch) -> Step:
  match m:
    case MNormal{}:
      step_normal(c)
    case MWord{acc}:
      match c:
        case CIdent{n}:
          Step{Nil{}, MWord{n <> acc}}
        case _:
          step_prefix(word_tok(acc), step_normal(c))
    case MSlash{}:
      match c:
        case CStar{}:
          Step{[TComment{}], MBlock{1n}}
        case _:
          step_prefix([TOther{}], step_normal(c))
    case MDash{}:
      match c:
        case CDash{}:
          Step{[TComment{}], MLineComment{}}
        case _:
          step_prefix([TOther{}], step_normal(c))
    case MLineComment{}:
      Step{Nil{}, MLineComment{}}
    case MBlock{d}:
      match c:
        case CStar{}:
          Step{Nil{}, MBlockStar{d}}
        case CSlash{}:
          Step{Nil{}, MBlockSlash{d}}
        case _:
          Step{Nil{}, MBlock{d}}
    case MBlockStar{d}:
      match c:
        case CSlash{}:
          Step{Nil{}, close_block(d)}
        case CStar{}:
          Step{Nil{}, MBlockStar{d}}
        case _:
          Step{Nil{}, MBlock{d}}
    case MBlockSlash{d}:
      match c:
        case CStar{}:
          Step{Nil{}, MBlock{1n+d}}
        case CSlash{}:
          Step{Nil{}, MBlockSlash{d}}
        case _:
          Step{Nil{}, MBlock{d}}
    case MSQ{}:
      match c:
        case CQuote{}:
          Step{Nil{}, MSQQuote{}}
        case _:
          Step{Nil{}, MSQ{}}
    case MSQQuote{}:
      match c:
        case CQuote{}:
          Step{Nil{}, MSQ{}}
        case _:
          step_normal(c)
    case MTag{acc}:
      match c:
        case CIdent{n}:
          Step{Nil{}, MTag{n <> acc}}
        case CDollar{}:
          Step{[TDollar{}], MDollar{acc}}
        case _:
          step_prefix(TOther{} <> word_tok(acc), step_normal(c))
    case MDollar{tag}:
      match c:
        case CDollar{}:
          Step{Nil{}, MDClose{tag, Nil{}}}
        case _:
          Step{Nil{}, MDollar{tag}}
    case MDClose{+tag, acc}:
      match c:
        case CIdent{n}:
          Step{Nil{}, MDClose{tag, n <> acc}}
        case CDollar{}:
          Step{Nil{}, dollar_close(nats_eq(acc, tag), tag)}
        case _:
          Step{Nil{}, MDollar{tag}}

# End of line: flush pending lookahead, report the end-of-line state.
def finish(m: Mode) -> Entry:
  match m:
    case MNormal{}:
      Entry{Nil{}, Normal{}}
    case MWord{acc}:
      Entry{word_tok(acc), Normal{}}
    case MSlash{}:
      Entry{[TOther{}], Normal{}}
    case MDash{}:
      Entry{[TOther{}], Normal{}}
    case MLineComment{}:
      Entry{Nil{}, Normal{}}
    case MBlock{d}:
      Entry{Nil{}, InBlockComment{d}}
    case MBlockStar{d}:
      Entry{Nil{}, InBlockComment{d}}
    case MBlockSlash{d}:
      Entry{Nil{}, InBlockComment{d}}
    case MSQ{}:
      Entry{Nil{}, InSingleQuote{}}
    case MSQQuote{}:
      Entry{Nil{}, Normal{}}
    case MTag{acc}:
      Entry{TOther{} <> word_tok(acc), Normal{}}
    case MDollar{tag}:
      Entry{Nil{}, InDollarQuote{tag}}
    case MDClose{tag, acc}:
      Entry{Nil{}, InDollarQuote{tag}}

# Start of line: resume the state carried over from the previous line.
def enter(s: St) -> Step:
  match s:
    case Normal{}:
      Step{Nil{}, MNormal{}}
    case InBlockComment{d}:
      Step{[TComment{}], MBlock{d}}
    case InSingleQuote{}:
      Step{[TString{}], MSQ{}}
    case InDollarQuote{tag}:
      Step{[TDollar{}], MDollar{tag}}

def finish_with(acc: List<&2, Tok>, e: Entry) -> Entry:
  match e:
    case Entry{ts, s}:
      Entry{tapp(acc, ts), s}

def lex_chars(cs: List<&2, Ch>, m: Mode, acc: List<&2, Tok>) -> Entry:
  match cs:
    case Nil{}:
      finish_with(acc, finish(m))
    case Con{c, rest}:
      +r = step(m, c)
      lex_chars(rest, step_mode(r), tapp(acc, step_toks(r)))

# lex_line(state, line) -> (tokens, next_state)
def lex_line(s: St, line: List<&2, Ch>) -> Entry:
  +r = enter(s)
  lex_chars(line, step_mode(r), step_toks(r))

# ---------------------------------------------------------------------------
# Full lexing and the line cache
# ---------------------------------------------------------------------------

# Lex every line, threading the end-of-line state; this IS the cache layout.
def lex_lines(doc: List<&2, List<&2, Ch>>, s: St) -> List<&2, Entry>:
  match doc:
    case Nil{}:
      Nil{}
    case Con{l, ls}:
      +e = lex_line(s, l)
      e <> lex_lines(ls, entry_end(e))

def flatten(es: List<&2, Entry>) -> List<&2, Tok>:
  match es:
    case Nil{}:
      Nil{}
    case Con{e, rest}:
      tapp(entry_toks(e), flatten(rest))

def lex_cache(doc: List<&2, List<&2, Ch>>) -> List<&2, Entry>:
  lex_lines(doc, Normal{})

# lex_full(doc): all tokens of the document, lexing every line from Normal.
def lex_full(doc: List<&2, List<&2, Ch>>) -> List<&2, Tok>:
  flatten(lex_lines(doc, Normal{}))

# Replace line k (out of range: unchanged).
def set_line(doc: List<&2, List<&2, Ch>>, k: Nat, line: List<&2, Ch>) -> List<&2, List<&2, Ch>>:
  match doc:
    case Nil{}:
      Nil{}
    case Con{l, ls}:
      match k:
        case 0n:
          line <> ls
        case 1n+p:
          l <> set_line(ls, p, line)

# ---------------------------------------------------------------------------
# Incremental re-lexing
# ---------------------------------------------------------------------------

# Early cutoff: if the fresh end state equals the cached one, the cached tail
# is reused verbatim; otherwise continue with the next line.
def relex_pick(hit: Bool, e: Entry, cs: List<&2, Entry>, k: Unit -> List<&2, Entry>) ->
  List<&2, Entry>:
  match hit:
    case True{}:
      e <> cs
    case False{}:
      e <> k(Unit{})

# Re-lex `doc` from state `s`; `cache[i]` is the cached entry of `doc[i]`.
def relex_scan(doc: List<&2, List<&2, Ch>>, s: St, cache: List<&2, Entry>) -> List<&2, Entry>:
  match doc:
    case Nil{}:
      Nil{}
    case Con{l, ls}:
      match cache:
        case Nil{}:
          lex_lines(l <> ls, s)
        case Con{c, +cs}:
          +e = lex_line(s, l)
          relex_pick(st_eq(entry_end(e), entry_end(c)), e, cs,
            u => relex_scan(ls, entry_end(e), cs))

# Lines that must be re-lexed unconditionally (an edited block of m lines
# before the last edited line), then early-cutoff scanning.
def relex_force(m: Nat, doc: List<&2, List<&2, Ch>>, s: St, cache: List<&2, Entry>) ->
  List<&2, Entry>:
  match m:
    case 0n:
      relex_scan(doc, s, cache)
    case 1n+q:
      match doc cache:
        case Nil{} _:
          Nil{}
        case Con{l, ls} Nil{}:
          lex_lines(l <> ls, s)
        case Con{l, ls} Con{c, cs}:
          +e = lex_line(s, l)
          e <> relex_force(q, ls, entry_end(e), cs)

# Reuse the k cached entries before the edit, then re-lex from line k.
def relex_go(k: Nat, m: Nat, doc: List<&2, List<&2, Ch>>, s: St, cache: List<&2, Entry>) ->
  List<&2, Entry>:
  match k:
    case 0n:
      relex_force(m, doc, s, cache)
    case 1n+p:
      match doc cache:
        case Nil{} _:
          Nil{}
        case Con{l, ls} Nil{}:
          lex_lines(l <> ls, s)
        case Con{l, ls} Con{+c, cs}:
          c <> relex_go(p, m, ls, entry_end(c), cs)

# Block edit: lines [k, k+m] were rewritten (m = 0: just line k).
def relex_edit(k: Nat, m: Nat, doc: List<&2, List<&2, Ch>>, cache: List<&2, Entry>) ->
  List<&2, Entry>:
  relex_go(k, m, doc, Normal{}, cache)

# relex_from(k, edited_doc, cached_lines): line k was edited.
def relex_from(k: Nat, doc: List<&2, List<&2, Ch>>, cache: List<&2, Entry>) -> List<&2, Entry>:
  relex_edit(k, 0n, doc, cache)

# ---------------------------------------------------------------------------
# Logical helpers
# ---------------------------------------------------------------------------

def bool_disc(b: Bool) -> Type:
  match b:
    case True{}:
      Unit
    case False{}:
      Empty

def empty_elim(-P: Type, x: Empty) -> P:
  match x:

def bool_clash(e: {True{} == False{} : Bool}) -> Empty:
  %e : bool_disc(_)
  Unit{}

def absurd_ft(-P: Type, e: {False{} == True{} : Bool}) -> P:
  empty_elim(P, bool_clash(Equal.sym(Bool, False{}, True{}, e)))

def nat_disc(n: Nat) -> Type:
  match n:
    case 0n:
      Unit
    case 1n+p:
      Empty

def nat_clash(-p: Nat, e: {0n == 1n+p : Nat}) -> Empty:
  %e : nat_disc(_)
  Unit{}

def absurd_zs(-P: Type, -p: Nat, e: {0n == 1n+p : Nat}) -> P:
  empty_elim(P, nat_clash(p, e))

def absurd_sz(-P: Type, -p: Nat, e: {1n+p == 0n : Nat}) -> P:
  empty_elim(P, nat_clash(p, Equal.sym(Nat, 1n+p, 0n, e)))

def dec(n: Nat) -> Nat:
  match n:
    case 0n:
      0n
    case 1n+p:
      p

def succ_inj(-a: Nat, -b: Nat, e: {1n+a == 1n+b : Nat}) -> {a == b : Nat}:
  Equal.cong(Nat, Nat, n => dec(n), 1n+a, 1n+b, e)

def and_true_l(a: Bool, -b: Bool, e: {Bool.and(a, b) == True{} : Bool}) -> {a == True{} : Bool}:
  match a:
    case True{}:
      {==}
    case False{}:
      absurd_ft({False{} == True{} : Bool}, e)

def and_true_r(a: Bool, -b: Bool, e: {Bool.and(a, b) == True{} : Bool}) -> {b == True{} : Bool}:
  match a:
    case True{}:
      e
    case False{}:
      absurd_ft({b == True{} : Bool}, e)

# ---------------------------------------------------------------------------
# Soundness of the state comparison (covers all four St constructors)
# ---------------------------------------------------------------------------

law nat_eq_sound:
  for +a: Nat
  for +b: Nat
  for e: {nat_eq(a, b) == True{} : Bool}
  {a == b : Nat}

def nat_eq_sound(a, b, e):
  match a b:
    case 0n 0n:
      {==}
    case 0n 1n+q:
      absurd_ft({0n == 1n+q : Nat}, e)
    case 1n+p 0n:
      absurd_ft({1n+p == 0n : Nat}, e)
    case 1n+p 1n+q:
      %nat_eq_sound(p, q, e) : {1n+p == 1n+_ : Nat}
      {==}

law nats_eq_sound:
  for +xs: List<&2, Nat>
  for +ys: List<&2, Nat>
  for +e: {nats_eq(xs, ys) == True{} : Bool}
  {xs == ys : List<&2, Nat>}

def nats_eq_sound(xs, ys, e):
  match xs ys:
    case Nil{} Nil{}:
      {==}
    case Nil{} Con{y, ys2}:
      absurd_ft({Nil{} == y <> ys2 : List<&2, Nat>}, e)
    case Con{x, xs2} Nil{}:
      absurd_ft({x <> xs2 == Nil{} : List<&2, Nat>}, e)
    case Con{+x, +xs2} Con{+y, +ys2}:
      %nat_eq_sound(x, y, and_true_l(nat_eq(x, y), nats_eq(xs2, ys2), e)) :
        {x <> xs2 == _ <> ys2 : List<&2, Nat>}
      %nats_eq_sound(xs2, ys2, and_true_r(nat_eq(x, y), nats_eq(xs2, ys2), e)) :
        {x <> xs2 == x <> _ : List<&2, Nat>}
      {==}

law st_eq_sound:
  for +a: St
  for +b: St
  for e: {st_eq(a, b) == True{} : Bool}
  {a == b : St}

def st_eq_sound(a, b, e):
  match a b:
    case Normal{} Normal{}:
      {==}
    case Normal{} InBlockComment{y}:
      absurd_ft({Normal{} == InBlockComment{y} : St}, e)
    case Normal{} InSingleQuote{}:
      absurd_ft({Normal{} == InSingleQuote{} : St}, e)
    case Normal{} InDollarQuote{u}:
      absurd_ft({Normal{} == InDollarQuote{u} : St}, e)
    case InBlockComment{x} Normal{}:
      absurd_ft({InBlockComment{x} == Normal{} : St}, e)
    case InBlockComment{+x} InBlockComment{+y}:
      %nat_eq_sound(x, y, e) : {InBlockComment{x} == InBlockComment{_} : St}
      {==}
    case InBlockComment{x} InSingleQuote{}:
      absurd_ft({InBlockComment{x} == InSingleQuote{} : St}, e)
    case InBlockComment{x} InDollarQuote{u}:
      absurd_ft({InBlockComment{x} == InDollarQuote{u} : St}, e)
    case InSingleQuote{} Normal{}:
      absurd_ft({InSingleQuote{} == Normal{} : St}, e)
    case InSingleQuote{} InBlockComment{y}:
      absurd_ft({InSingleQuote{} == InBlockComment{y} : St}, e)
    case InSingleQuote{} InSingleQuote{}:
      {==}
    case InSingleQuote{} InDollarQuote{u}:
      absurd_ft({InSingleQuote{} == InDollarQuote{u} : St}, e)
    case InDollarQuote{t} Normal{}:
      absurd_ft({InDollarQuote{t} == Normal{} : St}, e)
    case InDollarQuote{t} InBlockComment{y}:
      absurd_ft({InDollarQuote{t} == InBlockComment{y} : St}, e)
    case InDollarQuote{t} InSingleQuote{}:
      absurd_ft({InDollarQuote{t} == InSingleQuote{} : St}, e)
    case InDollarQuote{+t} InDollarQuote{+u}:
      %nats_eq_sound(t, u, e) : {InDollarQuote{t} == InDollarQuote{_} : St}
      {==}

# ---------------------------------------------------------------------------
# Core lemma: early-cutoff scanning is exact
# ---------------------------------------------------------------------------

def scan_step(b: Bool, +e: Entry, +c: Entry, +ls: List<&2, List<&2, Ch>>,
  eb: {st_eq(entry_end(e), entry_end(c)) == b : Bool},
  ih: {relex_scan(ls, entry_end(e), lex_lines(ls, entry_end(c)))
    == lex_lines(ls, entry_end(e)) : List<&2, Entry>}) ->
  {relex_pick(b, e, lex_lines(ls, entry_end(c)),
      u => relex_scan(ls, entry_end(e), lex_lines(ls, entry_end(c))))
    == e <> lex_lines(ls, entry_end(e)) : List<&2, Entry>}:
  match b:
    case True{}:
      %st_eq_sound(entry_end(e), entry_end(c), eb) :
        {e <> lex_lines(ls, _) == e <> lex_lines(ls, entry_end(e)) : List<&2, Entry>}
      {==}
    case False{}:
      %ih : {e <> relex_scan(ls, entry_end(e), lex_lines(ls, entry_end(c))) == e <> _ : List<&2, Entry>}
      {==}

# For ANY cached entry `c` of the (possibly edited) line `l`, as long as the
# cached tail is the lexing of `ls` from end(c), scanning yields the full lexing.
law scan_ok:
  for +ls: List<&2, List<&2, Ch>>
  for +l: List<&2, Ch>
  for +c: Entry
  for +s: St
  {relex_scan(l <> ls, s, c <> lex_lines(ls, entry_end(c))) == lex_lines(l <> ls, s) : List<&2, Entry>}

def scan_ok(ls, l, c, s):
  match ls:
    case Nil{}:
      scan_step(st_eq(entry_end(lex_line(s, l)), entry_end(c)), lex_line(s, l), c, Nil{},
        {==}, {==})
    case Con{+m, +ms}:
      scan_step(st_eq(entry_end(lex_line(s, l)), entry_end(c)), lex_line(s, l), c, m <> ms,
        {==}, scan_ok(ms, m, lex_line(entry_end(c), m), entry_end(lex_line(s, l))))

# ---------------------------------------------------------------------------
# THE B1 LAW — single edited line
# ---------------------------------------------------------------------------

law relex_go_set:
  for +k: Nat
  for +old: List<&2, List<&2, Ch>>
  for +line: List<&2, Ch>
  for +s: St
  {relex_go(k, 0n, set_line(old, k, line), s, lex_lines(old, s))
    == lex_lines(set_line(old, k, line), s) : List<&2, Entry>}

def relex_go_set(k, old, line, s):
  match k:
    case 0n:
      match old:
        case Nil{}:
          {==}
        case Con{+o, +os}:
          scan_ok(os, line, lex_line(s, o), s)
    case 1n+p:
      match old:
        case Nil{}:
          {==}
        case Con{+o, +os}:
          %relex_go_set(p, os, line, entry_end(lex_line(s, o))) :
            {lex_line(s, o) <> relex_go(p, 0n, set_line(os, p, line), entry_end(lex_line(s, o)),
                lex_lines(os, entry_end(lex_line(s, o))))
              == lex_line(s, o) <> _ : List<&2, Entry>}
          {==}

# Per-line form: the re-lexed cache equals the cache of a full re-lex.
law relex_lines_correct:
  for +k: Nat
  for +old: List<&2, List<&2, Ch>>
  for +line: List<&2, Ch>
  {relex_from(k, set_line(old, k, line), lex_cache(old))
    == lex_cache(set_line(old, k, line)) : List<&2, Entry>}

def relex_lines_correct(k, old, line):
  relex_go_set(k, old, line, Normal{})

# Token form: editing line k and running relex_from(k) gives exactly lex_full
# of the whole edited document.
law relex_correct:
  for +k: Nat
  for +old: List<&2, List<&2, Ch>>
  for +line: List<&2, Ch>
  {flatten(relex_from(k, set_line(old, k, line), lex_cache(old)))
    == lex_full(set_line(old, k, line)) : List<&2, Tok>}

def relex_correct(k, old, line):
  Equal.cong(List<&2, Entry>, List<&2, Tok>, es => flatten(es),
    relex_from(k, set_line(old, k, line), lex_cache(old)),
    lex_cache(set_line(old, k, line)),
    relex_lines_correct(k, old, line))

# ---------------------------------------------------------------------------
# Generalisation — block edits (insert / delete / replace several lines)
# ---------------------------------------------------------------------------
#
# The edited document is  pre ++ mid ++ [l] ++ suf  where `mid ++ [l]` are the
# rewritten lines. The Rust editor splices its cache to the same shape:
#   lex_lines(pre) ++ junk ++ [c] ++ cached_suffix
# where `junk` (one arbitrary entry per line of `mid`) and `c` are stale, and
# cached_suffix is the old lexing of `suf` from end(c) — exactly what the old
# cache holds when `c` is the old entry just before the unchanged suffix.

def dapp(xs: List<&2, List<&2, Ch>>, ys: List<&2, List<&2, Ch>>) -> List<&2, List<&2, Ch>>:
  match xs:
    case Nil{}:
      ys
    case Con{h, t}:
      h <> dapp(t, ys)

def eapp(xs: List<&2, Entry>, ys: List<&2, Entry>) -> List<&2, Entry>:
  match xs:
    case Nil{}:
      ys
    case Con{h, t}:
      h <> eapp(t, ys)

def dlen(xs: List<&2, List<&2, Ch>>) -> Nat:
  match xs:
    case Nil{}:
      0n
    case Con{h, t}:
      1n+dlen(t)

def elen(xs: List<&2, Entry>) -> Nat:
  match xs:
    case Nil{}:
      0n
    case Con{h, t}:
      1n+elen(t)

law force_ok:
  for +mid: List<&2, List<&2, Ch>>
  for +junk: List<&2, Entry>
  for +l: List<&2, Ch>
  for +suf: List<&2, List<&2, Ch>>
  for +c: Entry
  for +s: St
  for hj: {elen(junk) == dlen(mid) : Nat}
  {relex_force(dlen(mid), dapp(mid, l <> suf), s, eapp(junk, c <> lex_lines(suf, entry_end(c))))
    == lex_lines(dapp(mid, l <> suf), s) : List<&2, Entry>}

def force_ok(mid, junk, l, suf, c, s, hj):
  match mid junk:
    case Nil{} Nil{}:
      scan_ok(suf, l, c, s)
    case Nil{} Con{j, js}:
      absurd_sz({relex_force(0n, l <> suf, s, eapp(j <> js, c <> lex_lines(suf, entry_end(c))))
        == lex_lines(l <> suf, s) : List<&2, Entry>}, elen(js), hj)
    case Con{x, xs} Nil{}:
      absurd_zs({relex_force(dlen(x <> xs), dapp(x <> xs, l <> suf), s,
          c <> lex_lines(suf, entry_end(c)))
        == lex_lines(dapp(x <> xs, l <> suf), s) : List<&2, Entry>}, dlen(xs), hj)
    case Con{+x, +xs} Con{j, +js}:
      %force_ok(xs, js, l, suf, c, entry_end(lex_line(s, x)), succ_inj(elen(js), dlen(xs), hj)) :
        {lex_line(s, x) <> relex_force(dlen(xs), dapp(xs, l <> suf), entry_end(lex_line(s, x)),
            eapp(js, c <> lex_lines(suf, entry_end(c))))
          == lex_line(s, x) <> _ : List<&2, Entry>}
      {==}

law edit_go:
  for +pre: List<&2, List<&2, Ch>>
  for +mid: List<&2, List<&2, Ch>>
  for +l: List<&2, Ch>
  for +suf: List<&2, List<&2, Ch>>
  for +junk: List<&2, Entry>
  for +c: Entry
  for +s: St
  for hj: {elen(junk) == dlen(mid) : Nat}
  {relex_go(dlen(pre), dlen(mid), dapp(pre, dapp(mid, l <> suf)), s,
      eapp(lex_lines(pre, s), eapp(junk, c <> lex_lines(suf, entry_end(c)))))
    == lex_lines(dapp(pre, dapp(mid, l <> suf)), s) : List<&2, Entry>}

def edit_go(pre, mid, l, suf, junk, c, s, hj):
  match pre:
    case Nil{}:
      force_ok(mid, junk, l, suf, c, s, hj)
    case Con{+o, +os}:
      %edit_go(os, mid, l, suf, junk, c, entry_end(lex_line(s, o)), hj) :
        {lex_line(s, o) <> relex_go(dlen(os), dlen(mid), dapp(os, dapp(mid, l <> suf)),
            entry_end(lex_line(s, o)),
            eapp(lex_lines(os, entry_end(lex_line(s, o))),
              eapp(junk, c <> lex_lines(suf, entry_end(c)))))
          == lex_line(s, o) <> _ : List<&2, Entry>}
      {==}

# THEOREM (block edit): re-lexing a spliced cache is exactly the full lexing.
law relex_edit_correct:
  for +pre: List<&2, List<&2, Ch>>
  for +mid: List<&2, List<&2, Ch>>
  for +l: List<&2, Ch>
  for +suf: List<&2, List<&2, Ch>>
  for +junk: List<&2, Entry>
  for +c: Entry
  for hj: {elen(junk) == dlen(mid) : Nat}
  {flatten(relex_edit(dlen(pre), dlen(mid), dapp(pre, dapp(mid, l <> suf)),
      eapp(lex_cache(pre), eapp(junk, c <> lex_lines(suf, entry_end(c))))))
    == lex_full(dapp(pre, dapp(mid, l <> suf))) : List<&2, Tok>}

def relex_edit_correct(pre, mid, l, suf, junk, c, hj):
  Equal.cong(List<&2, Entry>, List<&2, Tok>, es => flatten(es),
    relex_edit(dlen(pre), dlen(mid), dapp(pre, dapp(mid, l <> suf)),
      eapp(lex_cache(pre), eapp(junk, c <> lex_lines(suf, entry_end(c))))),
    lex_cache(dapp(pre, dapp(mid, l <> suf))),
    edit_go(pre, mid, l, suf, junk, c, Normal{}, hj))

# ---------------------------------------------------------------------------
# Concrete witnesses (checked by evaluation)
# ---------------------------------------------------------------------------

def ends(es: List<&2, Entry>) -> List<&2, St>:
  match es:
    case Nil{}:
      Nil{}
    case Con{e, rest}:
      entry_end(e) <> ends(rest)

#   0: a /*          -> InBlockComment(1)
#   1: /* b */       -> InBlockComment(1)   (nested open + close)
#   2: */ 'x         -> InSingleQuote
#   3: ' $f$ ;       -> InDollarQuote(f)    (';' is inside the dollar body)
#   4: ; $f$ ;       -> Normal
def ex_doc() -> List<&2, List<&2, Ch>>:
  [[CIdent{1n}, CSpace{}, CSlash{}, CStar{}],
   [CSlash{}, CStar{}, CIdent{2n}, CStar{}, CSlash{}],
   [CStar{}, CSlash{}, CSpace{}, CQuote{}, CIdent{3n}],
   [CQuote{}, CSpace{}, CDollar{}, CIdent{7n}, CDollar{}, CSpace{}, CSemi{}],
   [CSemi{}, CSpace{}, CDollar{}, CIdent{7n}, CDollar{}, CSpace{}, CSemi{}]]

law ex_states:
  {ends(lex_cache(ex_doc())) == [InBlockComment{1n}, InBlockComment{1n}, InSingleQuote{},
    InDollarQuote{[7n]}, Normal{}] : List<&2, St>}

def ex_states():
  {==}

# Deleting the `/*` on line 0 changes every following boundary state.
law ex_relex_uncomment:
  {flatten(relex_from(0n, set_line(ex_doc(), 0n, [CIdent{1n}]), lex_cache(ex_doc())))
    == lex_full(set_line(ex_doc(), 0n, [CIdent{1n}])) : List<&2, Tok>}

def ex_relex_uncomment():
  {==}

# Editing inside the string on line 2 keeps its end state: early cutoff.
law ex_relex_cutoff:
  {relex_from(2n, set_line(ex_doc(), 2n, [CStar{}, CSlash{}, CQuote{}, CIdent{9n}]),
      lex_cache(ex_doc()))
    == lex_cache(set_line(ex_doc(), 2n, [CStar{}, CSlash{}, CQuote{}, CIdent{9n}])) : List<&2, Entry>}

def ex_relex_cutoff():
  {==}

# ---------------------------------------------------------------------------
# Contract mapping -> Rust crates/db-sql (1-to-1)
# ---------------------------------------------------------------------------
#   Bend                         Rust (crates/db-sql)
#   St                           lexer::LineState { Normal, InBlockComment(u32),
#                                  InSingleQuote, InDollarQuote(SmolStr) }   (derive Eq)
#   st_eq / st_eq_sound          LineState: PartialEq + Eq (derived => sound)
#   Mode / step / finish / enter lexer::LineLexer internal machine
#   Tok                          lexer::TokenKind (+ byte span in Rust)
#   Entry{toks, end}             lexer::LineEntry { tokens: Vec<Token>, end: LineState }
#   lex_line(s, line)            lexer::lex_line(start: &LineState, line: &str) -> LineEntry
#   lex_lines / lex_cache        lexer::LineCache::build(&Rope) (Vec<LineEntry>)
#   lex_full                     lexer::lex_full(&str) -> Vec<Token> (test oracle)
#   relex_from(k, doc, cache)    LineCache::relex_from(k, &Rope)   (single-line edit)
#   relex_edit(k, m, doc, cache) LineCache::apply_edit(k, removed, inserted, &Rope)
#                                  (Vec::splice of the cache, then force m lines, then scan)
#   relex_scan / relex_pick      early-cutoff loop: stop when new.end == cached.end
#   laws relex_correct /         proptest: random docs + random edits,
#   relex_edit_correct             cache.relex(..).flatten() == lex_full(edited)
