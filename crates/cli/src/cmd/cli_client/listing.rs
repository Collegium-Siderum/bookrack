// SPDX-License-Identifier: Apache-2.0

//! `bookrack list` — both catalogs from one verb, and the pieces every
//! listing shares.
//!
//! A listing addresses no namespace of its own, so the id it prints has
//! to carry the pipeline that answers it — otherwise `101` in a paper
//! table and `101` in a book table read as the same item. The id is
//! built through [`TypedItemId`] rather than by formatting the two
//! fields, so what a table prints is what `FromStr` reads back.
//!
//! The two catalogs are read by two methods and paged independently:
//! `--limit` bounds each side, and each side reports its own total. A
//! merged page would have to invent an order across two corpora that
//! share no sort key, so what this verb merges is the presentation,
//! not the result set. The `--json` payload says so in its shape — one
//! `items` array with each row naming its own kind, and a `pages` block
//! carrying only the sides that were actually asked.

use std::path::PathBuf;

use bookrack_cli::error::BookrackCliError;
use bookrack_cli::library_param::{PreparedCall, prepare};
use bookrack_cli::render::ctx;
use bookrack_cli::render::human::{basename_or_dash, truncate_to};
use bookrack_cli::render::table::RowTable;
use bookrack_cli_grammar::{FindArgs, ListArgs, Scope, SearchArgs};
use bookrack_core::{ItemKind, Problem, TypedItemId};
use eyre::Result;
use serde_json::{Map, Value, json};

use super::helpers;
use super::papers::format_paper_list;

/// One side of a listing: the pipeline it reads, the method that pages
/// it, the key its response carries rows under, and the renderer for
/// its table.
///
/// Held as data rather than as a `match` per question, so a side
/// cannot end up read through one pipeline's method and rendered as
/// another's.
struct Side {
    /// The pipeline whose rows this side carries.
    kind: ItemKind,
    /// Control-plane method that pages it.
    list_method: &'static str,
    /// Control-plane method that filters it.
    find_method: &'static str,
    /// Key the response carries its rows under.
    rows_key: &'static str,
    /// Human table for one page of it.
    table: fn(&Value) -> String,
}

const BOOK: Side = Side {
    kind: ItemKind::Book,
    list_method: "library.list_books",
    find_method: "library.find_books",
    rows_key: "books",
    table: format_book_list,
};

const PAPER: Side = Side {
    kind: ItemKind::Paper,
    list_method: "library.list_papers",
    find_method: "library.find_papers",
    rows_key: "papers",
    table: format_paper_list,
};

/// The sides one scope reaches, in the order they are printed.
///
/// Exhaustive on purpose: a fourth scope value fails to compile here
/// rather than silently reaching whichever sides a `_` arm picked.
fn sides(scope: Scope) -> &'static [Side] {
    match scope {
        Scope::Book => &[BOOK],
        Scope::Paper => &[PAPER],
        Scope::All => &[BOOK, PAPER],
    }
}

// Parallel implementation: cli-kind-verbs.
pub async fn list(args: ListArgs, runtime_dir: Option<PathBuf>) -> Result<()> {
    let params = page_params(args.limit, args.offset);
    let mut calls: Vec<(&Side, PreparedCall)> = Vec::new();
    for side in sides(args.scope) {
        calls.push((side, prepare(side.list_method, params.clone())?));
    }
    read_sides(calls, runtime_dir).await
}

// Parallel implementation: cli-kind-verbs.
pub async fn find(args: FindArgs, runtime_dir: Option<PathBuf>) -> Result<()> {
    let scope = args.scope;
    // Before the connection, not merely before the call: an invocation
    // refused here must not be able to read as a daemon that is down.
    refuse_filters_off_their_side(scope, &args)?;
    let mut calls: Vec<(&Side, PreparedCall)> = Vec::new();
    for side in sides(scope) {
        calls.push((
            side,
            prepare(side.find_method, find_params(side.kind, &args))?,
        ));
    }
    read_sides(calls, runtime_dir).await
}

/// Send each side's prepared call on one connection and print the
/// pages. Every side is prepared before the connection opens, so a
/// listing that names no library is refused before any daemon is
/// asked; the library the pages are printed under is the one the
/// calls named.
async fn read_sides(calls: Vec<(&Side, PreparedCall)>, runtime_dir: Option<PathBuf>) -> Result<()> {
    let library = calls
        .first()
        .and_then(|(_, call)| call.library())
        .map(String::from);
    let client = helpers::connect(runtime_dir.as_deref()).await?;
    let mut pages: Vec<(&Side, Value)> = Vec::new();
    for (side, call) in calls {
        pages.push((side, helpers::dispatch(&client, call).await?));
    }
    emit(&pages, library.as_deref());
    Ok(())
}

pub async fn search(args: SearchArgs, runtime_dir: Option<PathBuf>) -> Result<()> {
    let mut params = json!({
        "query": args.query,
        // Sent rather than left out: the method reads an absent kind as
        // the book side, which is a different default from this verb's.
        "kind": args.scope.to_string(),
    });
    if let Some(k) = args.top_k {
        params["top_k"] = Value::from(k);
    }
    let call = prepare("library.search", params)?;
    let library = call.library().map(String::from);
    let library = library.as_deref();
    let client = helpers::connect(runtime_dir.as_deref()).await?;
    let response = helpers::dispatch(&client, call).await?;
    let hits = response.as_array().map(Vec::as_slice).unwrap_or_default();

    if ctx().is_quiet() {
        return Ok(());
    }
    if ctx().is_json() {
        helpers::print_value(&compose_hits(hits, library));
    } else {
        println!("{}", render_hits(hits, library));
    }
    Ok(())
}

/// The `--json` payload for one search.
///
/// It has no `pages` block, and that absence is the shape rather than
/// an omission: the method answers with a bare array, `--top-k` is the
/// whole result set, and there is no offset to page from. Copying the
/// listing envelope would invent a pagination story the search side
/// does not have.
fn compose_hits(hits: &[Value], library: Option<&str>) -> Value {
    let items: Vec<Value> = hits.iter().map(cited_row).collect();
    let mut out = Map::new();
    out.insert("items".to_string(), Value::Array(items));
    if let Some(name) = library {
        out.insert("library".to_string(), Value::from(name));
    }
    Value::Object(out)
}

/// One hit with the id that addresses the item it came from.
///
/// The kind is read back off the hit's own `kind` string — the third
/// place the vocabulary is crossed, after the id parser and the scope
/// flag. A hit naming a kind this build does not know keeps every
/// field it arrived with and gains no `id`: a string assembled from an
/// unknown kind would look like an id and resolve to nothing.
fn cited_row(hit: &Value) -> Value {
    let mut obj = hit.as_object().cloned().unwrap_or_default();
    let id = hit
        .get("kind")
        .and_then(Value::as_str)
        .and_then(ItemKind::from_scope_str)
        .zip(hit.get("intake_id").and_then(Value::as_i64))
        .and_then(|(kind, intake_id)| row_id(kind, intake_id));
    if let Some(id) = id {
        obj.insert("id".to_string(), Value::from(id.to_string()));
    }
    Value::Object(obj)
}

/// The human rendering of a result set: one numbered paragraph per
/// hit, then the library they came from.
fn render_hits(hits: &[Value], library: Option<&str>) -> String {
    if hits.is_empty() {
        return match library {
            Some(name) => format!("no passages match\nlibrary: {name}"),
            None => "no passages match".to_string(),
        };
    }
    let mut out = String::new();
    for (n, hit) in hits.iter().enumerate() {
        let breadcrumb = match hit.get("breadcrumb").and_then(Value::as_str) {
            Some(trail) if !trail.is_empty() => truncate_to(trail, 56),
            // A passage whose ancestors carry no title still has to
            // occupy the column, or the id and score shift left and
            // stop lining up with the rows above.
            _ => "-".to_string(),
        };
        let id = cited_row(hit)
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("-")
            .to_string();
        out.push_str(&format!("{}. {breadcrumb}  {id}  {}\n", n + 1, score(hit)));
        let text = hit.get("text").and_then(Value::as_str).unwrap_or("");
        out.push_str(&format!("   {}\n", truncate_to(text, 100)));
    }
    match library {
        Some(name) => out.push_str(&format!("library: {name}")),
        None => out.truncate(out.trim_end().len()),
    }
    out
}

/// The relevance figure a hit is labelled with.
///
/// Which one it is has to be said, because the two run in opposite
/// directions: a distance is a gap and smaller is nearer, a rerank
/// score is a judgement and larger is more relevant. An unlabelled
/// number would be read as whichever the reader last saw.
fn score(hit: &Value) -> String {
    if let Some(score) = hit.get("rerank_score").and_then(Value::as_f64) {
        format!("rerank {score:.3}")
    } else if let Some(distance) = hit.get("distance").and_then(Value::as_f64) {
        format!("distance {distance:.3}")
    } else {
        "-".to_string()
    }
}

/// Print one set of pages in whichever form the invocation asked for,
/// under the library the calls named.
fn emit(pages: &[(&Side, Value)], library: Option<&str>) {
    if ctx().is_quiet() {
        return;
    }
    if ctx().is_json() {
        helpers::print_value(&compose(pages, library));
    } else {
        println!("{}", render(pages, library));
    }
}

/// Paging parameters, sent to each side unchanged. The server-side cap
/// is not restated here: a second copy of that number would drift from
/// the one `config fixed` reports.
fn page_params(limit: Option<u32>, offset: Option<u32>) -> Value {
    let mut params = json!({});
    if let Some(n) = limit {
        params["limit"] = Value::from(n);
    }
    if let Some(n) = offset {
        params["offset"] = Value::from(n);
    }
    params
}

/// The side-specific filters an invocation actually passed, each with
/// the catalog that carries its column.
///
/// A shared filter is absent from this list by construction: the two
/// catalogs both answer it, so there is nothing to refuse.
fn filters_bound_to_one_side(args: &FindArgs) -> Vec<(&'static str, ItemKind)> {
    [
        ("--format", ItemKind::Book, args.format.is_some()),
        ("--year", ItemKind::Paper, args.year.is_some()),
        ("--venue", ItemKind::Paper, args.venue.is_some()),
        ("--doi", ItemKind::Paper, args.doi.is_some()),
        ("--awaiting-text", ItemKind::Book, args.awaiting_text),
    ]
    .into_iter()
    .filter_map(|(flag, kind, passed)| passed.then_some((flag, kind)))
    .collect()
}

/// Refuse a side-specific filter under a scope that reaches the other
/// side.
///
/// `clap`'s `requires` covers only half of this: it can insist that
/// `--scope` be present alongside `--format`, but it has no way to say
/// which *value* that scope must take. The other half is judged here,
/// where the report can explain which catalog carries the column
/// instead of reporting an invalid value.
///
/// Left to the daemon, the same invocation would come back as a params
/// error from whichever side does not know the field — a message about
/// a wire key, for a flag the operator typed by name.
fn refuse_filters_off_their_side(scope: Scope, args: &FindArgs) -> Result<(), BookrackCliError> {
    let reached: Vec<ItemKind> = sides(scope).iter().map(|side| side.kind).collect();
    for (flag, kind) in filters_bound_to_one_side(args) {
        if reached != [kind] {
            let side = kind.as_scope_str();
            return Err(BookrackCliError::FilterOffItsSide {
                problem: Problem::new(format!("{flag} filters the {side} side only"))
                    .detail(format!(
                        "The {side} catalog carries this column and the other one has no \
                         equivalent, so the filter has nothing to match on the side this \
                         scope also reaches."
                    ))
                    .hint(format!("Pass --scope {side} to filter on it.")),
            });
        }
    }
    Ok(())
}

/// One side's filter parameters.
///
/// Only the keys that side's method declares are sent. Filtering here
/// rather than sending everything to both is what makes the refusal
/// above meaningful: `#[serde(default)]` on the parameter structs
/// means a side would silently ignore a field it does not carry, and
/// the invocation would come back with an unfiltered page rather than
/// an error.
// Parallel implementation: cli-kind-verbs.
fn find_params(kind: ItemKind, args: &FindArgs) -> Value {
    let mut params = Map::new();
    let mut put = |key: &str, value: Option<&str>| {
        if let Some(value) = value {
            params.insert(key.to_string(), Value::from(value));
        }
    };
    put("title_substring", args.title.substring());
    put("contributor_name", args.contributor.as_deref());
    put("contributor_role", args.contributor_role.as_deref());
    match kind {
        ItemKind::Book => put("format", args.format.as_deref()),
        ItemKind::Paper => {
            put("year", args.year.as_deref());
            put("venue_substring", args.venue.as_deref());
            put("doi", args.doi.as_deref());
        }
        // No method filters reference rows; `sides` never yields it.
        ItemKind::Reference => {}
    }
    for (key, values) in [("language", &args.language), ("statuses", &args.status)] {
        if !values.is_empty() {
            params.insert(
                key.to_string(),
                Value::Array(values.iter().map(|v| Value::from(v.as_str())).collect()),
            );
        }
    }
    // Sent only when asked for: a `false` is the absence of the filter.
    if args.awaiting_text && kind == ItemKind::Book {
        params.insert("awaiting_text".to_string(), Value::Bool(true));
    }
    if let Some(n) = args.limit {
        params.insert("limit".to_string(), Value::from(n));
    }
    if let Some(n) = args.offset {
        params.insert("offset".to_string(), Value::from(n));
    }
    Value::Object(params)
}

/// The id a listing row prints for one catalog row, or `None` for a
/// kind whose rows are not addressed by an intake id.
///
/// The kind comes from the caller because the catalog does not carry
/// it: `intake` rows are separated by which database file they live
/// in, not by a column, so a table that reads one side names that side
/// and a merged listing takes the kind from the row's own side.
///
/// Built through [`TypedItemId`] rather than by formatting the kind and
/// the id into a string. Formatting would also produce something with a
/// colon in it, for a kind that has no such syntax and for a payload
/// shape the kind does not take — and the round-trip is the whole point
/// of printing the id this way.
pub(super) fn row_id(kind: ItemKind, intake_id: i64) -> Option<TypedItemId> {
    match kind {
        ItemKind::Book => Some(TypedItemId::Book(intake_id)),
        ItemKind::Paper => Some(TypedItemId::Paper(intake_id)),
        // A reference book is addressed by its slug; there is no
        // integer to render.
        ItemKind::Reference => None,
    }
}

/// The `--json` payload for one invocation.
///
/// Assembled here rather than forwarded, because no single method
/// answers this verb. Three properties the shape commits to:
///
///   * `items` is flat and every row names its own `kind`, so a
///     consumer never has to know which side it is reading;
///   * `pages` carries only the sides that were asked, so a total of
///     zero and a side that was not read stay distinguishable;
///   * `library` is absent rather than null when the daemon could not
///     be asked.
///
/// Row fields are carried over untouched: this adds `id` and `kind`
/// and renames nothing, so a reader can still resolve the rest against
/// the method's own documented summary.
fn compose(pages: &[(&Side, Value)], library: Option<&str>) -> Value {
    let mut items = Vec::new();
    let mut page_totals = Map::new();
    for (side, response) in pages {
        for row in rows_of(side, response) {
            items.push(with_id(side.kind, row));
        }
        let mut page = Map::new();
        for key in ["total", "truncated"] {
            if let Some(value) = response.get(key) {
                page.insert(key.to_string(), value.clone());
            }
        }
        page_totals.insert(side.kind.as_scope_str().to_string(), Value::Object(page));
    }
    let mut out = Map::new();
    out.insert("items".to_string(), Value::Array(items));
    out.insert("pages".to_string(), Value::Object(page_totals));
    if let Some(name) = library {
        out.insert("library".to_string(), Value::from(name));
    }
    Value::Object(out)
}

/// One response's rows, or nothing when the side reported none.
fn rows_of<'a>(side: &Side, response: &'a Value) -> &'a [Value] {
    response
        .get(side.rows_key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

/// One catalog row with its typed id and its kind alongside the fields
/// the method sent.
fn with_id(kind: ItemKind, row: &Value) -> Value {
    let mut obj = row.as_object().cloned().unwrap_or_default();
    obj.insert("kind".to_string(), Value::from(kind.as_scope_str()));
    if let Some(id) = row
        .get("intake_id")
        .and_then(Value::as_i64)
        .and_then(|intake_id| row_id(kind, intake_id))
    {
        obj.insert("id".to_string(), Value::from(id.to_string()));
    }
    Value::Object(obj)
}

/// The human rendering: one section per side, then the library the
/// rows came from.
///
/// A section is named only when there is more than one: a heading over
/// the single table a `--scope book` page can hold states something the
/// command line already said.
fn render(pages: &[(&Side, Value)], library: Option<&str>) -> String {
    let name_sections = pages.len() > 1;
    let mut out = String::new();
    for (side, response) in pages {
        if name_sections {
            out.push_str(side.rows_key);
            out.push('\n');
        }
        out.push_str(&(side.table)(response));
        out.push('\n');
    }
    match library {
        Some(name) => out.push_str(&format!("library: {name}")),
        // Trailing blank lines would be the only trace of a row that is
        // absent on purpose.
        None => out.truncate(out.trim_end().len()),
    }
    out
}

/// The count line a page ends on, or `None` when there is nothing to
/// say: a response that carries no total says nothing about the size of
/// the result set, and neither does the footer.
///
/// Shared by both sides so the two tables cannot come to word the same
/// fact differently.
pub(super) fn page_footer(response: &Value, shown: usize) -> Option<String> {
    let total = response.get("total").and_then(Value::as_u64)?;
    let truncated = response
        .get("truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if truncated {
        Some(format!(
            "(showing {shown} of {total}; pass --limit to see more)"
        ))
    } else if total as usize != shown {
        Some(format!("({shown} of {total})"))
    } else {
        None
    }
}

/// Renders one `library.list_books` page as a table of `id`, `title`,
/// `author`, `format`, and `status`, each cell cut to a fixed width. A
/// row whose title was never extracted shows its `source_filename` in
/// the title cell instead, so the row is still identifiable without
/// widening the table; the cell reads `-` only when neither is
/// recorded.
///
/// The columns are the book summary's own, which is why they do not
/// match the paper table's: `format` and `status` have no paper-side
/// counterpart worth a column, and `year` and `container` have no
/// book-side one.
// Parallel implementation: cli-item-rendering.
fn format_book_list(response: &Value) -> String {
    let books = response.get("books").and_then(Value::as_array);
    let rows = match books {
        Some(arr) if !arr.is_empty() => arr,
        _ => return "no books match".to_string(),
    };
    // A page filtered to the scans awaiting text carries a block on
    // every row, and is printed as the worklist it is.
    let table = if rows[0].get("awaiting_text").is_some_and(Value::is_object) {
        awaiting_text_table(rows)
    } else {
        book_table(rows)
    };
    let mut out = table.render();
    if let Some(footer) = page_footer(response, rows.len()) {
        out.push('\n');
        out.push_str(&footer);
    }
    out
}

/// The id cell of one book row.
fn book_id_cell(row: &Value) -> String {
    row.get("intake_id")
        .and_then(Value::as_i64)
        .and_then(|i| row_id(ItemKind::Book, i))
        .map(|id| id.to_string())
        .unwrap_or_else(|| "-".to_string())
}

/// One row per scan source awaiting text: its id, page count, the
/// basename of the file to read it from, and why its text layer was
/// rejected. The full paths are in the `--json` rows.
fn awaiting_text_table(rows: &[Value]) -> RowTable {
    let mut table = RowTable::new(["id", "pages", "source", "reason"]);
    for row in rows {
        let block = row.get("awaiting_text");
        let field = |key: &str| block.and_then(|b| b.get(key));
        let pages = field("pages")
            .and_then(Value::as_i64)
            .map(|n| n.to_string())
            .unwrap_or_else(|| "-".to_string());
        let source = field("source_path")
            .and_then(Value::as_str)
            .map(|p| basename_or_dash(Some(p)).to_string())
            .unwrap_or_else(|| "-".to_string());
        let reason = field("reason")
            .and_then(Value::as_str)
            .map(|r| truncate_to(r, 60))
            .unwrap_or_else(|| "-".to_string());
        table.push_row([book_id_cell(row), pages, source, reason]);
    }
    table
}

fn book_table(rows: &[Value]) -> RowTable {
    let mut table = RowTable::new(["id", "title", "author", "format", "status"]);
    for row in rows {
        let id = book_id_cell(row);
        let title = row
            .get("title")
            .and_then(Value::as_str)
            .or_else(|| row.get("source_filename").and_then(Value::as_str))
            .map(|s| truncate_to(s, 48))
            .unwrap_or_else(|| "-".to_string());
        let author = row
            .get("top_contributor")
            .and_then(Value::as_str)
            .map(|s| truncate_to(s, 24))
            .unwrap_or_else(|| "-".to_string());
        let format = row
            .get("format")
            .and_then(Value::as_str)
            .unwrap_or("-")
            .to_string();
        let status = row
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("-")
            .to_string();
        table.push_row([id, title, author, format, status]);
    }
    table
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use bookrack_cli::render::OutputMode;
    use bookrack_cli_grammar::TitleFilter;
    use bookrack_runtime::control::methods::method_signatures;

    use super::super::papers::paper_list_output;
    use super::*;

    /// Every kind is answered, and the two that carry an intake id
    /// render the id the parser reads back for that same kind.
    ///
    /// The round trip goes through the kind as well as the number: an
    /// implementation that projected both catalogs onto one prefix
    /// would still produce a parseable id, and would still name the
    /// wrong item.
    #[test]
    fn each_kind_projects_onto_the_id_that_addresses_it() {
        assert_eq!(row_id(ItemKind::Book, 12), Some(TypedItemId::Book(12)));
        assert_eq!(row_id(ItemKind::Paper, 12), Some(TypedItemId::Paper(12)));
        assert_eq!(row_id(ItemKind::Reference, 12), None);

        for kind in [ItemKind::Book, ItemKind::Paper] {
            let rendered = row_id(kind, 12)
                .expect("an intake-addressed kind")
                .to_string();
            let parsed = TypedItemId::from_str(&rendered).expect("a rendered id parses");
            assert_eq!(
                parsed.kind(),
                kind,
                "{rendered:?} reads back as {:?}",
                parsed.kind()
            );
        }
    }

    /// The first cell of every body row of a rendered table, in row
    /// order. The tables draw their borders with box-drawing characters
    /// and an id carries no whitespace, so the leading token of a body
    /// row is the whole id cell.
    fn id_cells(table: &str) -> Vec<String> {
        table
            .lines()
            .filter(|line| line.starts_with('\u{2502}'))
            .skip(1)
            .filter_map(|line| {
                line.trim_matches('\u{2502}')
                    .split_whitespace()
                    .next()
                    .map(str::to_string)
            })
            .collect()
    }

    /// Every id a paper listing prints parses back to the item it
    /// names.
    ///
    /// Asserted by reading each cell back rather than by matching a
    /// prefix: an implementation that pastes a kind string in front of
    /// the number would satisfy "contains a colon" while printing
    /// something no command accepts.
    #[test]
    fn every_id_a_paper_listing_prints_reads_back_as_the_paper_it_names() {
        let table = format_paper_list(&paper_page());
        let cells = id_cells(&table);
        assert_eq!(cells.len(), 2, "one id cell per row in:\n{table}");
        for (cell, intake_id) in cells.iter().zip([101, 102]) {
            assert_eq!(
                TypedItemId::from_str(cell).map_err(|e| e.to_string()),
                Ok(TypedItemId::Paper(intake_id)),
                "the id cell {cell:?} is not an id any command accepts, in:\n{table}"
            );
        }
    }

    /// Every id a book listing prints parses back the same way. The
    /// book table is new, so it gets the assertion in its own right
    /// rather than inheriting the paper table's.
    #[test]
    fn every_id_a_book_listing_prints_reads_back_as_the_book_it_names() {
        let table = format_book_list(&book_page());
        let cells = id_cells(&table);
        assert_eq!(cells.len(), 2, "one id cell per row in:\n{table}");
        for (cell, intake_id) in cells.iter().zip([12, 13]) {
            assert_eq!(
                TypedItemId::from_str(cell).map_err(|e| e.to_string()),
                Ok(TypedItemId::Book(intake_id)),
                "the id cell {cell:?} is not an id any command accepts, in:\n{table}"
            );
        }
    }

    fn awaiting_text_page() -> Value {
        json!({
            "books": [
                {
                    "intake_id": 7,
                    "title": null,
                    "format": "pdf",
                    "status": "needs_ocr",
                    "awaiting_text": {
                        "source_path": "/store/books/7.pdf",
                        "pages": 12,
                        "reason": "no usable text layer",
                    },
                },
                {
                    "intake_id": 8,
                    "status": "needs_ocr",
                    "awaiting_text": { "source_path": null, "pages": null, "reason": null },
                },
            ],
            "total": 2,
            "truncated": false,
        })
    }

    /// A page of scans awaiting text prints what producing the text
    /// needs, under the same typed id the book listing prints.
    #[test]
    fn a_page_of_scans_awaiting_text_prints_pages_source_and_reason() {
        let table = format_book_list(&awaiting_text_page());
        let header = table
            .lines()
            .find(|line| line.starts_with('\u{2502}'))
            .expect("a header row");
        let columns: Vec<&str> = header.trim_matches('\u{2502}').split_whitespace().collect();
        assert_eq!(columns, ["id", "pages", "source", "reason"], "{table}");
        assert!(table.contains("7.pdf"), "{table}");
        assert!(
            !table.contains("/store/books"),
            "the basename only: {table}"
        );
        assert!(table.contains("no usable text layer"), "{table}");

        let cells = id_cells(&table);
        for (cell, intake_id) in cells.iter().zip([7, 8]) {
            assert_eq!(
                TypedItemId::from_str(cell).map_err(|e| e.to_string()),
                Ok(TypedItemId::Book(intake_id)),
                "the id cell {cell:?} is not an id any command accepts, in:\n{table}"
            );
        }
        assert_eq!(cells.len(), 2, "{table}");
        assert_eq!(
            page_footer(&awaiting_text_page(), 2),
            None,
            "a full page states no count"
        );
    }

    /// `--awaiting-text` is a book-side filter: it is sent to the book
    /// side alone, and refused under a scope that reaches the papers.
    #[test]
    fn awaiting_text_is_sent_to_the_book_side_and_refused_off_it() {
        let mut args = every_filter();
        let book = find_params(ItemKind::Book, &args);
        assert_eq!(book.get("awaiting_text"), Some(&json!(true)), "{book}");
        let paper = find_params(ItemKind::Paper, &args);
        assert_eq!(paper.get("awaiting_text"), None, "{paper}");

        args.format = None;
        args.year = None;
        args.venue = None;
        args.doi = None;
        for scope in [Scope::All, Scope::Paper] {
            let refused = refuse_filters_off_their_side(scope, &args)
                .expect_err("--awaiting-text does not apply to the paper side");
            let BookrackCliError::FilterOffItsSide { problem } = refused else {
                panic!("a filter off its side should be its own refusal");
            };
            assert_eq!(
                problem.summary,
                "--awaiting-text filters the book side only"
            );
        }
        refuse_filters_off_their_side(Scope::Book, &args)
            .expect("--awaiting-text applies to the book side");
    }

    /// A typed id is composed by the human renderer and reaches no
    /// forwarded payload.
    ///
    /// Both branches are asserted from the same response, because what
    /// discriminates is that they disagree: an implementation that
    /// projected the id onto the response before choosing a branch
    /// would satisfy the human half and put `paper:101` on the wire
    /// shape a script reads. `--json` on a namespaced verb is
    /// documented against `library.list_papers`, and a key the CLI
    /// invented would make that document wrong.
    #[test]
    fn a_typed_id_reaches_the_table_and_not_the_forwarded_payload() {
        let response = json!({
            "papers": [{ "intake_id": 101, "title": "Alpha" }],
            "total": 1,
            "truncated": false,
        });

        let table = paper_list_output(OutputMode::Human, &response).expect("a human table");
        assert!(
            table.contains("paper:101"),
            "the table should print the typed id:\n{table}"
        );

        let payload = paper_list_output(OutputMode::Json, &response).expect("a json payload");
        let parsed: Value = serde_json::from_str(&payload).expect("one JSON document");
        assert_eq!(
            parsed, response,
            "the forwarded payload is not the response it was given"
        );
        assert!(
            !payload.contains("paper:") && !payload.contains("book:"),
            "a typed id reached the forwarded payload:\n{payload}"
        );
    }

    fn book_page() -> Value {
        json!({
            "books": [
                { "intake_id": 12, "title": "Alpha", "status": "ready", "format": "epub" },
                { "intake_id": 13, "title": "Beta", "status": "pending", "format": "pdf" },
            ],
            "total": 7,
            "truncated": false,
        })
    }

    fn paper_page() -> Value {
        json!({
            "papers": [
                { "intake_id": 101, "title": "Gamma" },
                { "intake_id": 102, "title": "Delta" },
            ],
            "total": 3,
            "truncated": true,
        })
    }

    fn both_sides() -> Vec<(&'static Side, Value)> {
        vec![(&BOOK, book_page()), (&PAPER, paper_page())]
    }

    /// Each side reports its own total, under its own key.
    ///
    /// The tempting simplification is one `total` summing both sides.
    /// It cannot be right: the two sides page independently, so a sum
    /// answers no question a reader can act on — neither "how many more
    /// books are there" nor "did this page cover the papers".
    #[test]
    fn each_side_keeps_its_own_page_totals() {
        let composed = compose(&both_sides(), None);
        assert_eq!(composed["pages"]["book"]["total"], json!(7));
        assert_eq!(composed["pages"]["paper"]["total"], json!(3));
        assert_eq!(composed["pages"]["book"]["truncated"], json!(false));
        assert_eq!(composed["pages"]["paper"]["truncated"], json!(true));
    }

    /// A side that was not read has no entry at all.
    ///
    /// An implementation that always emitted both skeletons would make
    /// "this side holds nothing" and "this side was not asked"
    /// indistinguishable — and the first is a fact about the library
    /// while the second is a fact about the command.
    #[test]
    fn a_side_that_was_not_read_carries_no_page_block() {
        let composed = compose(&[(&BOOK, book_page())], None);
        assert!(composed["pages"].get("book").is_some(), "{composed}");
        assert_eq!(
            composed["pages"].get("paper"),
            None,
            "a side that was never asked reported a page: {composed}"
        );
    }

    /// Every row's prefix comes from the side that answered it.
    ///
    /// The failure this pins is specific to the merged payload: an
    /// implementation taking the kind from `--scope` rather than from
    /// the row would be correct on both single-sided scopes and wrong
    /// on half the rows under `--scope all`.
    #[test]
    fn every_row_names_the_side_it_came_from() {
        let composed = compose(&both_sides(), None);
        let items = composed["items"].as_array().expect("an items array");
        assert_eq!(items.len(), 4, "{composed}");
        for item in items {
            let id = item["id"].as_str().expect("every row carries an id");
            let parsed = TypedItemId::from_str(id).expect("a listed id parses");
            assert_eq!(
                parsed.kind().as_scope_str(),
                item["kind"].as_str().expect("every row names its kind"),
                "row {item} prints an id from another pipeline"
            );
        }
        assert_eq!(items[0]["id"], json!("book:12"));
        assert_eq!(items[2]["id"], json!("paper:101"));
        assert_eq!(
            items[0]["title"],
            json!("Alpha"),
            "the row's own fields are carried over untouched"
        );
    }

    /// The scope vocabulary is the catalog's own, and the kind with no
    /// listing is absent from it.
    ///
    /// `reference` is not a `--scope` value because no method lists
    /// reference rows. Asserting only the two present values would let
    /// a third be added silently, which is the mistake that reads as
    /// generous and produces a flag value nothing answers.
    #[test]
    fn the_scope_vocabulary_matches_the_catalog_scope_strings() {
        assert_eq!(Scope::Book.to_string(), ItemKind::Book.as_scope_str());
        assert_eq!(Scope::Paper.to_string(), ItemKind::Paper.as_scope_str());
        let values: Vec<String> = <Scope as clap::ValueEnum>::value_variants()
            .iter()
            .map(Scope::to_string)
            .collect();
        assert_eq!(values, ["book", "paper", "all"]);
        assert!(
            !values.contains(&ItemKind::Reference.as_scope_str().to_string()),
            "reference became a scope value without a method that lists it: {values:?}"
        );
    }

    /// Every method this verb sends is one the daemon answers, and one
    /// the library selection is routed into.
    ///
    /// The client-wide scan in `helpers` only sees literals sitting in
    /// the method argument of a call; here they sit in a table and
    /// reach `dispatch` through a variable, so these would otherwise
    /// cross the wire unchecked. The `library_key` half is what makes
    /// `--library` reach both sides without a line of wiring in this
    /// module.
    #[test]
    fn every_method_this_verb_sends_is_routed_by_the_daemon() {
        for side in sides(Scope::All) {
            for method in [side.list_method, side.find_method] {
                let sig = method_signatures()
                    .iter()
                    .find(|sig| sig.name == method)
                    .unwrap_or_else(|| panic!("`{method}` is not in the daemon's method table"));
                assert_eq!(
                    sig.library_key,
                    Some("library"),
                    "`{method}` does not take a library selection"
                );
            }
        }
    }

    /// Sections are named when a page holds more than one, and not when
    /// it holds one.
    #[test]
    fn sections_are_named_only_when_a_page_holds_more_than_one() {
        let both = render(&both_sides(), None);
        assert!(both.starts_with("books\n"), "{both}");
        assert!(both.contains("\npapers\n"), "{both}");

        let one = render(&[(&PAPER, paper_page())], None);
        assert!(
            !one.contains("papers\n"),
            "a single-sided page named its only section:\n{one}"
        );
    }

    /// The library row is the last line when there is an answer, and no
    /// line at all when there is not.
    #[test]
    fn the_library_row_is_printed_only_when_it_can_be_answered() {
        let named = render(&[(&BOOK, book_page())], Some("alpha"));
        assert!(named.ends_with("\nlibrary: alpha"), "{named}");

        let unanswered = render(&[(&BOOK, book_page())], None);
        assert!(!unanswered.contains("library:"), "{unanswered}");
        assert!(
            !unanswered.ends_with('\n'),
            "an absent library row left a trailing blank line:\n{unanswered:?}"
        );
    }

    fn every_filter() -> FindArgs {
        FindArgs {
            scope: Scope::All,
            title: TitleFilter {
                word: None,
                title: Some("t".into()),
            },
            contributor: Some("c".into()),
            contributor_role: Some("editor".into()),
            language: vec!["en".into()],
            status: vec!["ready".into()],
            format: Some("epub".into()),
            year: Some("2020".into()),
            venue: Some("v".into()),
            doi: Some("10.0/x".into()),
            awaiting_text: true,
            limit: None,
            offset: None,
        }
    }

    /// Each side is sent the keys its own method declares, and none of
    /// the other's.
    ///
    /// This cannot be caught downstream: both parameter structs are
    /// `#[serde(default)]` throughout, so a side handed the other's
    /// keys ignores them silently and answers with a page filtered by
    /// less than the operator asked for. The wrong answer looks like a
    /// right one.
    #[test]
    fn each_side_is_sent_only_the_filters_it_carries() {
        let args = every_filter();

        let book = find_params(ItemKind::Book, &args);
        let book = book.as_object().expect("an object");
        assert_eq!(book.get("format"), Some(&json!("epub")));
        for paper_only in ["year", "venue_substring", "doi"] {
            assert_eq!(
                book.get(paper_only),
                None,
                "the book side was sent {paper_only:?}: {book:?}"
            );
        }

        let paper = find_params(ItemKind::Paper, &args);
        let paper = paper.as_object().expect("an object");
        assert_eq!(paper.get("year"), Some(&json!("2020")));
        assert_eq!(paper.get("venue_substring"), Some(&json!("v")));
        assert_eq!(paper.get("doi"), Some(&json!("10.0/x")));
        assert_eq!(
            paper.get("format"),
            None,
            "the paper side was sent a book-only filter: {paper:?}"
        );

        for shared in ["title_substring", "contributor_name", "contributor_role"] {
            assert!(book.contains_key(shared), "book side lost {shared:?}");
            assert!(paper.contains_key(shared), "paper side lost {shared:?}");
        }
        assert_eq!(book.get("language"), Some(&json!(["en"])));
        assert_eq!(paper.get("statuses"), Some(&json!(["ready"])));
    }

    /// The `find` arguments one command line parses to, through the
    /// binary's own grammar.
    fn parse_find(argv: &[&str]) -> Result<FindArgs, clap::Error> {
        use clap::Parser;
        let cli =
            crate::Cli::try_parse_from(std::iter::once("bookrack").chain(argv.iter().copied()))?;
        match cli.command {
            crate::Command::Find(args) => Ok(args),
            _ => panic!("{argv:?} parsed as another command"),
        }
    }

    /// A bare word after `find` is the title filter: each side is sent
    /// exactly what `--title` with the same word sends it.
    #[test]
    fn a_bare_word_is_the_title_filter() {
        let bare = parse_find(&["find", "Kafka"])
            .expect("find takes the title as its positional argument");
        let flagged = parse_find(&["find", "--title", "Kafka"]).expect("find --title parses");
        for kind in [ItemKind::Book, ItemKind::Paper] {
            let params = find_params(kind, &bare);
            assert_eq!(
                params.get("title_substring"),
                Some(&json!("Kafka")),
                "{kind:?} side: {params}"
            );
            assert_eq!(params, find_params(kind, &flagged), "{kind:?} side");
        }
    }

    /// The bare word and `--title` together are refused as a conflict
    /// rather than one silently winning over the other.
    #[test]
    fn a_bare_word_and_the_title_flag_conflict() {
        let refused = parse_find(&["find", "Kafka", "--title", "Trial"])
            .expect_err("two titles in one invocation");
        assert_eq!(
            refused.kind(),
            clap::error::ErrorKind::ArgumentConflict,
            "{refused}"
        );
    }

    /// A filter nobody passed is absent from the parameters rather
    /// than sent as null or as an empty list. An empty `statuses`
    /// array is a filter matching nothing, which is not what "no
    /// `--status`" means.
    #[test]
    fn an_unused_filter_is_not_sent_at_all() {
        let args = FindArgs {
            scope: Scope::All,
            title: TitleFilter::default(),
            contributor: None,
            contributor_role: None,
            language: Vec::new(),
            status: Vec::new(),
            format: None,
            year: None,
            venue: None,
            doi: None,
            awaiting_text: false,
            limit: Some(5),
            offset: None,
        };
        let params = find_params(ItemKind::Paper, &args);
        assert_eq!(params, json!({ "limit": 5 }), "{params}");
    }

    /// A side-specific filter is refused unless the scope is exactly
    /// its own side, and the report names the side rather than the
    /// value.
    #[test]
    fn a_side_specific_filter_is_refused_off_its_side() {
        let mut args = every_filter();
        args.awaiting_text = false;
        args.format = None;
        args.venue = None;
        args.doi = None;

        for scope in [Scope::All, Scope::Book] {
            let refused = refuse_filters_off_their_side(scope, &args)
                .expect_err("--year does not apply to the book side");
            let BookrackCliError::FilterOffItsSide { problem } = refused else {
                panic!("a filter off its side should be its own refusal");
            };
            assert_eq!(problem.summary, "--year filters the paper side only");
            assert!(
                problem.data.detail.is_some(),
                "the refusal states no detail"
            );
            let hint = problem.data.hint.expect("the refusal offers no hint");
            assert!(
                hint.contains("--scope paper"),
                "the hint should name the scope that works: {hint}"
            );
        }

        refuse_filters_off_their_side(Scope::Paper, &args)
            .expect("--year applies to the paper side");
    }

    /// The book-side filter is refused the same way, from the other
    /// direction. One side asserted alone would pass an
    /// implementation that hard-coded the paper side.
    #[test]
    fn the_book_side_filter_is_refused_from_the_other_direction() {
        let mut args = every_filter();
        args.year = None;
        args.venue = None;
        args.doi = None;

        let refused = refuse_filters_off_their_side(Scope::Paper, &args)
            .expect_err("--format does not apply to the paper side");
        let BookrackCliError::FilterOffItsSide { problem } = refused else {
            panic!("a filter off its side should be its own refusal");
        };
        assert_eq!(problem.summary, "--format filters the book side only");

        refuse_filters_off_their_side(Scope::Book, &args)
            .expect("--format applies to the book side");
    }

    /// A page with no side-specific filter is never refused, whatever
    /// the scope: the shared columns are on both catalogs.
    #[test]
    fn a_shared_filter_is_accepted_under_every_scope() {
        let mut args = every_filter();
        args.awaiting_text = false;
        args.format = None;
        args.year = None;
        args.venue = None;
        args.doi = None;
        for scope in [Scope::All, Scope::Book, Scope::Paper] {
            refuse_filters_off_their_side(scope, &args)
                .unwrap_or_else(|_| panic!("a shared filter was refused under {scope}"));
        }
    }

    fn mixed_hits() -> Vec<Value> {
        vec![
            json!({
                "text": "a book passage",
                "breadcrumb": "Container \u{203a} Section",
                "intake_id": 12,
                "kind": "book",
                "distance": 0.184_f64,
            }),
            json!({
                "text": "a paper passage",
                "breadcrumb": "",
                "intake_id": 101,
                "kind": "paper",
                "distance": 0.212_f64,
            }),
        ]
    }

    /// Every hit's id prefix comes from that hit's own kind.
    ///
    /// A merged result set is the only place this can go wrong, and it
    /// goes wrong quietly: an implementation taking the prefix from
    /// `--scope` would be right on both single-sided searches and wrong
    /// on half the rows of the merged one, printing ids that resolve to
    /// real items in the other catalog.
    #[test]
    fn every_hit_is_cited_by_the_pipeline_that_indexed_it() {
        let composed = compose_hits(&mixed_hits(), None);
        let items = composed["items"].as_array().expect("an items array");
        assert_eq!(items[0]["id"], json!("book:12"));
        assert_eq!(items[1]["id"], json!("paper:101"));
        for item in items {
            let id = item["id"].as_str().expect("every hit carries an id");
            let parsed = TypedItemId::from_str(id).expect("a cited id parses");
            assert_eq!(
                parsed.kind().as_scope_str(),
                item["kind"].as_str().expect("every hit names its kind"),
            );
        }
    }

    /// A hit naming a kind this build does not know is printed without
    /// an id rather than with one assembled from the unknown string.
    ///
    /// The assembled form is the tempting shortcut and it is worse than
    /// nothing: it looks exactly like an id, and `show` would refuse it
    /// with a message about an unknown kind rather than about a hit
    /// this build cannot address.
    #[test]
    fn a_hit_of_an_unknown_kind_is_cited_without_an_id() {
        let hits = vec![json!({
            "text": "a passage",
            "breadcrumb": "",
            "intake_id": 5,
            "kind": "chapter",
            "distance": 0.3_f64,
        })];
        let composed = compose_hits(&hits, None);
        let item = &composed["items"][0];
        assert_eq!(
            item.get("id"),
            None,
            "an unknown kind was given an id: {item}"
        );
        assert_eq!(
            item["intake_id"],
            json!(5),
            "the hit's own fields are carried over untouched"
        );
        let rendered = render_hits(&hits, None);
        assert!(
            !rendered.contains("chapter:"),
            "an id was assembled from an unknown kind:\n{rendered}"
        );
    }

    /// The figure each hit is labelled with is the one that ordered
    /// the results, and the label says which it is.
    ///
    /// A renderer that always printed `distance` would be wrong on a
    /// reranking library in a way no assertion on the number alone can
    /// catch: the two are both small floats, and only the ordering they
    /// imply differs.
    #[test]
    fn a_hit_names_the_figure_it_is_scored_by() {
        let mut reranked = mixed_hits()[0].clone();
        reranked["rerank_score"] = json!(0.91_f64);
        let with_rerank = render_hits(&[reranked], None);
        assert!(with_rerank.contains("rerank 0.910"), "{with_rerank}");
        assert!(
            !with_rerank.contains("distance"),
            "both figures were printed, so neither says which ordered the results:\n\
             {with_rerank}"
        );

        let without = render_hits(&mixed_hits()[..1], None);
        assert!(without.contains("distance 0.184"), "{without}");
        assert!(!without.contains("rerank"), "{without}");
    }

    /// The search payload has no `pages` block: the method answers with
    /// a bare array and there is nothing to page.
    #[test]
    fn a_search_payload_carries_no_page_block() {
        let composed = compose_hits(&mixed_hits(), Some("alpha"));
        assert_eq!(
            composed.get("pages"),
            None,
            "the listing envelope was copied onto a surface with no paging: {composed}"
        );
        assert!(composed.get("items").is_some(), "{composed}");
        assert_eq!(composed["library"], json!("alpha"));
    }

    /// A passage whose ancestors carry no title still occupies the
    /// breadcrumb column, so the ids below it stay in line.
    #[test]
    fn a_hit_without_a_breadcrumb_still_holds_its_column() {
        let rendered = render_hits(&mixed_hits()[1..], None);
        let first = rendered.lines().next().expect("a first line");
        assert!(first.starts_with("1. -  paper:101"), "{first:?}");
    }

    /// The library is absent from the payload rather than null, so a
    /// consumer testing for the key gets the same answer the human row
    /// gives by not printing.
    #[test]
    fn an_unanswerable_library_is_absent_from_the_payload() {
        let composed = compose(&both_sides(), None);
        assert_eq!(composed.get("library"), None, "{composed}");
        let named = compose(&both_sides(), Some("alpha"));
        assert_eq!(named["library"], json!("alpha"));
    }
}
