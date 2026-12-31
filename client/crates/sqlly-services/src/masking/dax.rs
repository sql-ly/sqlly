//! DAX as far as masking needs it: the names a query says, and whether a
//! result can hold a column's values without the query naming that column.
//!
//! A DAX query returns a table under its own column names, and gives a column
//! another name only by naming it (`"x", [Email]`). Whatever can do so in
//! another way is refused here: `TOCSV` writes every column into one, and a
//! function that is not listed may do anything.

use sqlly_lang::dax::lexer::{Token, TokenKind, lex};
use sqlly_lang::dax::{QueryLanguage, queries, unquote};
use unicode_normalization::char::is_combining_mark;

use super::trace::MAX_TOKENS;

/// Words that are neither names nor functions, unless a column follows: in
/// `Start[Email]` it is a table.
const KEYWORDS: &str = "\
    define evaluate measure column table var function return order by asc desc start at in not \
    true false mparameter";

/// Functions that return no column under another name unless it is named.
/// Left out on purpose: `TOCSV`, `TOJSON`, `EVALUATEANDLOG`,
/// `COLUMNSTATISTICS` (the lowest and highest value of each column) and
/// `DETAILROWS` (columns chosen by the model). `ALLEXCEPT`, `TREATAS` and
/// `UNION` have rules of their own.
const FUNCTIONS: &str = "\
    abs accrint accrintm acos acosh acot acoth addcolumns addmissingitems all allcrossfiltered \
    allnoblankrow allselected amordegrc amorlinc and approximatedistinctcount asin asinh \
    atan atanh average averagea averagex beta.dist beta.inv bitand bitlshift bitor bitrshift bitxor \
    blank calculate calculatetable calendar calendarauto ceiling chisq.dist chisq.dist.rt chisq.inv \
    chisq.inv.rt closingbalancemonth closingbalancequarter closingbalanceweek closingbalanceyear \
    coalesce collapse collapseall combin combina combinevalues concatenate concatenatex confidence.norm confidence.t \
    contains containsrow containsstring containsstringexact convert cos cosh cot coth count counta \
    countax countblank countrows countx coupdaybs coupdays coupdaysnc coupncd coupnum couppcd \
    crossfilter crossjoin cumipmt cumprinc currency currentgroup datatable date dateadd datediff \
    datesbetween datesinperiod datesmtd datesqtd dateswtd datesytd datevalue day db ddb degrees disc \
    distinct distinctcount distinctcountnoblank divide dollarde dollarfr duration earlier earliest \
    edate effect endofmonth endofquarter endofweek endofyear eomonth even exact except exp \
    expand expandall
    expon.dist fact false filter filters find first firstdate firstnonblank firstnonblankvalue fixed floor \
    format fv gcd generate generateall generateseries geomean geomeanx groupby hasonefilter \
    hasonevalue hour if if.eager iferror ignore index info.columns info.measures info.relationships \
    info.tables info.view.columns info.view.measures info.view.relationships info.view.tables int \
    intersect intrate ipmt isafter isatlevel isblank isboolean iscrossfiltered iscurrency isdatetime isdecimal \
    isdouble isempty iserror iseven isfiltered isinscope isint64 isinteger islogical isnontext \
    isnumber isnumeric iso.ceiling isodd isonorafter ispmt isselectedmeasure isstring issubtotal istext keepfilters \
    last lastdate lastnonblank lastnonblankvalue lcm left len linest linestx ln log log10 lookupvalue \
    lower matchby max maxa maxx mduration median medianx mid min mina minute minx mod month movingaverage mround \
    nameof naturalinnerjoin naturalleftouterjoin networkdays next nextday nextmonth nextquarter nextweek \
    nextyear nominal nonvisual norm.dist norm.inv norm.s.dist norm.s.inv not now nper odd oddfprice \
    oddfyield oddlprice oddlyield offset openingbalancemonth openingbalancequarter openingbalanceweek \
    openingbalanceyear or orderby parallelperiod partitionby path pathcontains pathitem \
    pathitemreverse pathlength pduration percentile.exc percentile.inc percentilex.exc \
    percentilex.inc permut pi pmt poisson.dist power ppmt previous previousday previousmonth previousquarter \
    previousweek previousyear price pricedisc pricemat product productx pv quarter quotient radians \
    rand randbetween rank rank.eq rankx rate received related relatedtable removefilters replace \
    rept right rollup rollupaddissubtotal rollupgroup rollupissubtotal round rounddown roundup row \
    rownumber rri runningsum sameperiodlastyear sample search second selectcolumns selectedmeasure selectedmeasureformatstring \
    selectedmeasurename selectedvalue sign sin sinh \
    sln sqrt sqrtpi startofmonth startofquarter startofweek startofyear stdev.p stdev.s stdevx.p \
    stdevx.s substitute substitutewithindex sum summarize summarizecolumns sumx switch syd t.dist \
    t.dist.2t t.dist.rt t.inv t.inv.2t tan tanh tbilleq tbillprice tbillyield time timevalue today \
    topn topnskip totalmtd totalqtd totalwtd totalytd trim true trunc unichar unicode upper userculture userelationship username userobjectid \
    userprincipalname \
    utcnow utctoday value values var.p var.s varx.p varx.s vdb weekday weeknum window xirr xnpv year \
    yearfrac yield yielddisc yieldmat";

/// Functions whose columns all come from what their arguments name.
const NAMED_TABLES: &str = "row selectcolumns summarize summarizecolumns";

/// Functions that give the columns they are called with.
const COLUMN_TABLES: &str = "all distinct values";

/// A DAX query, by the names in it.
pub(super) struct Dax {
    /// The tables, columns, measures and variables it names, without quotes.
    pub names: Vec<String>,
    /// Whether it returns no column under another name without naming it.
    pub followed: bool,
    /// Whether it can be nothing else than DAX.
    pub certain: bool,
    /// For each of `names`, the table written before a column, unless the
    /// query makes tables or columns of its own.
    tables: Vec<Option<String>>,
}

impl Dax {
    /// `None` when `text` does not start as a DAX query does. `DEFINE x = 10`
    /// is also a line of an Oracle script.
    pub fn read(text: &str) -> Option<Self> {
        let first = first_word(text);
        let defines = first.eq_ignore_ascii_case("define");
        if !defines && !first.eq_ignore_ascii_case("evaluate") {
            return None;
        }
        let tokens: Vec<Token> = lex(text)
            .into_iter()
            .filter(|token| !token.kind.is_trivia())
            .collect();
        let query = Tokens { text, all: &tokens };
        if defines {
            let start = tokens
                .iter()
                .position(|token| token.is_word(text, "define"))?;
            let evaluates = tokens.iter().any(|token| token.is_word(text, "evaluate"));
            if !query.is_word_of(start + 1, DEFINED) || !evaluates {
                return None;
            }
        }
        let mut names = Vec::new();
        let mut tables = Vec::new();
        let mut certain = queries(text)
            .iter()
            .all(|query| query.language == QueryLanguage::Dax);
        let mut followed = tokens.len() <= MAX_TOKENS;
        // The function of each open bracket, and how many commas it had.
        let mut open: Vec<(String, usize)> = Vec::new();
        for (at, token) in tokens.iter().enumerate() {
            let own = token.text(text);
            let next = |ahead: usize| query.kind(at + ahead);
            let word = own.to_lowercase();
            let mut name = None;
            certain &= token.kind != TokenKind::Ident || !listed("select from with", &word);
            match token.kind {
                TokenKind::QuotedName => name = Some(unquote(own)),
                TokenKind::Bracketed => {
                    name = Some(unquote(own));
                    let table = at.checked_sub(1).and_then(|before| query.table(before));
                    if let Some(table) = table {
                        names.push(unquote(own));
                        tables.push(Some(table));
                        continue;
                    }
                }
                TokenKind::Ident
                    if listed(KEYWORDS, &word) && next(1) != Some(TokenKind::Bracketed) => {}
                TokenKind::Ident if next(1) == Some(TokenKind::LParen) => {
                    followed &= match word.as_str() {
                        // It gives the columns of a table other names.
                        "treatas" => {
                            next(2) == Some(TokenKind::LBrace)
                                || query
                                    .column_table(at + 2)
                                    .is_some_and(|end| query.kind(end) == Some(TokenKind::Comma))
                        }
                        // It gives the columns of the others the names of the
                        // first.
                        "union" => query.names_all_columns(at + 1),
                        // As a table it can leave a column that is not named.
                        "allexcept" => open.last().is_some_and(|(function, commas)| {
                            *commas > 0 && listed("calculate calculatetable", function)
                        }),
                        _ => listed(FUNCTIONS, &word),
                    };
                }
                TokenKind::Ident => {
                    name = Some(own.to_string());
                }
                // An open quote hides what follows it; `|` is not DAX.
                TokenKind::Unterminated => {
                    name = Some(own.to_string());
                    certain = false;
                }
                TokenKind::Op if own == "|" => certain = false,
                // An accent that is a character of its own cuts a name in two.
                TokenKind::Op if own.chars().all(is_combining_mark) => certain = false,
                TokenKind::LParen | TokenKind::LBrace => {
                    let function = at.checked_sub(1).map(|before| tokens[before]);
                    let function = function
                        .filter(|before| {
                            token.kind == TokenKind::LParen && before.kind == TokenKind::Ident
                        })
                        .map(|before| before.text(text).to_lowercase());
                    open.push((function.unwrap_or_default(), 0));
                }
                TokenKind::RParen | TokenKind::RBrace => {
                    open.pop();
                }
                TokenKind::Comma => {
                    if let Some((_, commas)) = open.last_mut() {
                        *commas += 1;
                    }
                }
                _ => {}
            }
            if let Some(name) = name {
                names.push(name);
                tables.push(None);
            }
        }
        // `TABLE Vendor = Customer` makes `Vendor[Email]` another column.
        let makes_columns =
            |token: &Token| token.is_word(text, "table") || token.is_word(text, "column");
        if tokens.iter().any(makes_columns) {
            tables.fill(None);
        }
        Some(Self {
            names,
            followed: followed && certain,
            certain,
            tables,
        })
    }

    /// Its names without the columns that are written with their table and
    /// that `shown` says are exempt.
    pub fn names_except(&self, shown: impl Fn(&str, &str) -> bool) -> Vec<String> {
        let kept = self.names.iter().zip(&self.tables).filter(|(name, table)| {
            !table
                .as_deref()
                .is_some_and(|table| shown(table, name.as_str()))
        });
        kept.map(|(name, _)| name.clone()).collect()
    }
}

/// What can follow `DEFINE` in DAX.
const DEFINED: &str = "column function measure mparameter table var";

struct Tokens<'a> {
    text: &'a str,
    all: &'a [Token],
}

impl Tokens<'_> {
    fn kind(&self, at: usize) -> Option<TokenKind> {
        self.all.get(at).map(|token| token.kind)
    }

    fn is_word_of(&self, at: usize, words: &str) -> bool {
        self.all.get(at).is_some_and(|token| {
            token.kind == TokenKind::Ident && listed(words, &token.text(self.text).to_lowercase())
        })
    }

    /// The table whose name ends at `at`, right before a column.
    fn table(&self, at: usize) -> Option<String> {
        let token = self.all.get(at)?;
        let joined = self
            .all
            .get(at + 1)
            .is_some_and(|next| next.start == token.end);
        match token.kind {
            TokenKind::QuotedName => Some(unquote(token.text(self.text))),
            TokenKind::Ident if joined => Some(token.text(self.text).to_string()),
            _ => None,
        }
    }

    /// Where a call such as `VALUES(Region[Name])` that starts at `at` ends,
    /// if columns are all it is called with.
    fn column_table(&self, at: usize) -> Option<usize> {
        if !self.is_word_of(at, COLUMN_TABLES) || self.kind(at + 1) != Some(TokenKind::LParen) {
            return None;
        }
        let mut at = at + 2;
        loop {
            if matches!(self.kind(at)?, TokenKind::QuotedName | TokenKind::Ident) {
                at += 1;
            }
            if self.kind(at)? != TokenKind::Bracketed {
                return None;
            }
            match self.kind(at + 1)? {
                TokenKind::Comma => at += 2,
                TokenKind::RParen => return Some(at + 2),
                _ => return None,
            }
        }
    }

    /// Whether each argument of the call whose bracket opens at `open` is a
    /// table with only columns that the query names.
    fn names_all_columns(&self, open: usize) -> bool {
        let mut at = open + 1;
        loop {
            let end = if self.is_word_of(at, NAMED_TABLES) {
                self.close(at + 1)
            } else {
                self.column_table(at)
            };
            match end.map(|end| (end, self.kind(end))) {
                Some((end, Some(TokenKind::Comma))) => at = end + 1,
                Some((_, Some(TokenKind::RParen))) => return true,
                _ => return false,
            }
        }
    }

    /// The token after the bracket that closes the one at `open`.
    fn close(&self, open: usize) -> Option<usize> {
        let mut depth = 0_usize;
        for (at, token) in self.all.iter().enumerate().skip(open) {
            match token.kind {
                TokenKind::LParen | TokenKind::LBrace => depth += 1,
                TokenKind::RParen | TokenKind::RBrace => depth = depth.checked_sub(1)?,
                _ => {}
            }
            if depth == 0 {
                return (at > open).then_some(at + 1);
            }
        }
        None
    }
}

fn listed(words: &str, word: &str) -> bool {
    words.split_ascii_whitespace().any(|own| own == word)
}

/// The first word of `text` after spaces, comments and `;`.
fn first_word(text: &str) -> &str {
    let mut rest = text;
    loop {
        rest = rest.trim_start_matches(|c: char| {
            c.is_whitespace()
                || matches!(c, ';' | '\u{feff}' | '\u{200b}' | '\u{200c}' | '\u{200d}')
        });
        let after = if rest.starts_with("//") || rest.starts_with("--") {
            rest.find(['\n', '\r']).map(|end| &rest[end..])
        } else if let Some(comment) = rest.strip_prefix("/*") {
            comment.find("*/").map(|end| &comment[end + 2..])
        } else {
            let end = rest.find(|c: char| !c.is_alphanumeric() && c != '_');
            return &rest[..end.unwrap_or(rest.len())];
        };
        match after {
            Some(after) => rest = after,
            None => return "",
        }
    }
}
