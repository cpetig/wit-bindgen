include!(env!("BINDINGS"));

use crate::exports::test::list_of_borrows::user::{Guest, Pair, Thing};

struct Component;

export!(Component);

fn all(things: &[&Thing]) -> Vec<u32> {
    things.iter().map(|t| t.value()).collect()
}

impl Guest for Component {
    fn values(things: Vec<&Thing>, single: &Thing) -> Vec<u32> {
        let mut result = all(&things);
        result.push(single.value());
        result
    }

    fn nested(things: Vec<Vec<&Thing>>, pairs: Vec<Pair<'_>>) -> Vec<u32> {
        let mut result: Vec<u32> = things.iter().flat_map(|t| all(t)).collect();
        for pair in pairs {
            result.push(pair.x.value());
            result.extend(pair.y.map(|y| y.value()));
        }
        result
    }

    async fn asynchronous(things: Vec<&Thing>) -> Vec<u32> {
        let mut result = all(&things);
        // the borrows are still valid later
        wit_bindgen::yield_async().await;
        result.extend(all(&things));
        result
    }
}
