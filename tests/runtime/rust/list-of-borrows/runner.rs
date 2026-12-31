include!(env!("BINDINGS"));

use crate::test::list_of_borrows::{things::Thing, user::*};

struct Component;

export!(Component);

impl Guest for Component {
    async fn run() {
        // enough to need more memory for the handles several times
        let things: Vec<Thing> = (0..100).map(Thing::new).collect();
        let borrows: Vec<&Thing> = things.iter().collect();
        let mut expected: Vec<u32> = (0..100).collect();

        // The host traps if a borrow isn't dropped before the call returns, or dropped twice
        assert_eq!(values(&[], &things[7]), [7]);
        expected.push(7);
        assert_eq!(values(&borrows, &things[7]), expected);

        let lists = [&borrows[..3], &[], &borrows[50..52]].map(|l| l.to_vec());
        let pairs = [
            Pair {
                x: &things[1],
                y: None,
            },
            Pair {
                x: &things[2],
                y: Some(&things[2]),
            },
        ];
        assert_eq!(nested(&lists, &pairs), [0, 1, 2, 50, 51, 1, 2, 2]);

        let result = asynchronous(borrows).await;
        assert_eq!(result, (0..100).chain(0..100).collect::<Vec<u32>>());
        // traps if there is a borrow left
        drop(things);
    }
}
