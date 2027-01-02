//! The search form of the vector stores. It writes a request, which can be
//! changed before it is sent.

use gpui_component::input::{Input, InputState};
use sqlly_docstore::vector::{SearchBy, VectorSearch, pinecone, qdrant};

use super::*;

/// Records a search asks for. The number is in the request, to be changed.
const NEAREST: usize = 10;

pub(super) struct Search {
    near: Entity<InputState>,
    filter: Entity<InputState>,
}

#[derive(Debug, PartialEq)]
enum Problem {
    Near,
    Filter,
}

impl Search {
    pub(super) fn new(window: &mut Window, cx: &mut Context<DocumentsView>) -> Self {
        let near = cx.new(|cx| {
            InputState::new(window, cx).placeholder(localization::input_placeholder(
                window,
                cx,
                "workbench.documents.near_placeholder",
            ))
        });
        let filter = cx.new(|cx| {
            InputState::new(window, cx).placeholder(localization::input_placeholder(
                window,
                cx,
                "workbench.documents.search_filter_placeholder",
            ))
        });
        Self { near, filter }
    }

    pub(super) fn clear(&self, window: &mut Window, cx: &mut Context<DocumentsView>) {
        for input in [&self.near, &self.filter] {
            input.update(cx, |input, cx| input.set_value("", window, cx));
        }
    }
}

/// Whether `db` has a search form.
fn searches(db: Option<DatabaseType>) -> bool {
    matches!(db, Some(DatabaseType::Qdrant | DatabaseType::Pinecone))
}

/// The request for the records of `container` nearest to `near`: numbers in
/// brackets, or the ID of a stored record.
fn request_for(
    db: DatabaseType,
    container: &Container,
    near: &str,
    filter: &str,
) -> Result<String, Problem> {
    let (near, filter) = (near.trim(), filter.trim());
    let by = if near.starts_with('[') {
        let vector: Vec<f32> = serde_json::from_str(near).map_err(|_| Problem::Near)?;
        if vector.is_empty() || !vector.iter().all(|number| number.is_finite()) {
            return Err(Problem::Near);
        }
        SearchBy::Vector(vector)
    } else if near.is_empty() {
        return Err(Problem::Near);
    } else {
        SearchBy::Record(near.to_string())
    };
    let filter = match filter {
        "" => None,
        text => Some(
            serde_json::from_str(text)
                .ok()
                .filter(serde_json::Value::is_object)
                .ok_or(Problem::Filter)?,
        ),
    };
    // A Pinecone namespace is inside its index.
    let (index, namespace) = match &container.parent {
        Some(index) if db == DatabaseType::Pinecone => {
            (index.clone(), Some(container.name.clone()))
        }
        _ => (container.name.clone(), None),
    };
    let search = VectorSearch {
        container: index,
        namespace,
        by,
        filter,
        limit: NEAREST,
    };
    Ok(match db {
        DatabaseType::Pinecone => pinecone::search_statement(&search),
        _ => qdrant::search_statement(&search),
    })
}

impl DocumentsView {
    fn write_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(db), Some(container)) = (self.engine(), &self.collection) else {
            return;
        };
        let search = &self.browse.search;
        let near = search.near.read(cx).value();
        let filter = search.filter.read(cx).value();
        match request_for(db, container, &near, &filter) {
            Ok(request) => {
                self.browse.notice = None;
                self.browse
                    .request
                    .update(cx, |input, cx| input.set_value(request, window, cx));
            }
            Err(problem) => {
                let key = match problem {
                    Problem::Near => "workbench.documents.near_invalid",
                    Problem::Filter => "workbench.documents.search_filter_invalid",
                };
                self.browse.notice = Some((false, localization::text(key)));
            }
        }
        cx.notify();
    }

    /// `None` for a store that does not search by vector.
    pub(super) fn render_search(&self, cx: &mut Context<Self>) -> Option<Div> {
        if !searches(self.engine()) {
            return None;
        }
        let search = &self.browse.search;
        Some(
            controls()
                .items_end()
                .child(field(
                    localization::text("workbench.documents.near_label"),
                    Input::new(&search.near),
                ))
                .child(field(
                    localization::text("workbench.documents.search_filter_label"),
                    Input::new(&search.filter),
                ))
                .child(
                    Button::new("documents-write-search")
                        .label(localization::text(
                            "workbench.documents.write_search_button",
                        ))
                        .small()
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.write_search(window, cx);
                        })),
                ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn container(name: &str, parent: Option<&str>) -> Container {
        Container {
            name: name.into(),
            parent: parent.map(str::to_string),
            kind: "collection".into(),
        }
    }

    fn body(statement: &str) -> serde_json::Value {
        serde_json::from_str(statement.strip_prefix("query ").unwrap()).unwrap()
    }

    #[test]
    fn the_form_writes_each_stores_own_request() {
        let docs = container("docs", None);
        let made = request_for(DatabaseType::Qdrant, &docs, " [0.1, 2] ", "").unwrap();
        assert_eq!(
            body(&made),
            serde_json::json!({"collection": "docs", "query": [0.1, 2], "limit": 10})
        );
        let made = request_for(DatabaseType::Qdrant, &docs, "7", "{\"must\":[]}").unwrap();
        assert_eq!(body(&made)["query"], 7);
        assert!(body(&made)["filter"].is_object());

        let eu = container("eu", Some("shop"));
        let made = request_for(DatabaseType::Pinecone, &eu, "a-1", "").unwrap();
        assert_eq!(
            body(&made),
            serde_json::json!({"index": "shop", "namespace": "eu", "id": "a-1", "topK": 10})
        );
    }

    #[test]
    fn unusable_input_is_named() {
        let docs = container("docs", None);
        let ask = |near, filter| request_for(DatabaseType::Qdrant, &docs, near, filter);
        for near in ["", "[]", "[1, \"a\"]", "[1", "[1e99]"] {
            assert_eq!(ask(near, ""), Err(Problem::Near), "{near}");
        }
        for filter in ["{", "3", "[]"] {
            assert_eq!(ask("7", filter), Err(Problem::Filter), "{filter}");
        }
    }
}
