include!(env!("BINDINGS"));

use crate::exports::test::list_of_borrows::things::{Guest, GuestThing};

struct Component;

export!(Component);

struct MyThing(u32);

impl Guest for Component {
    type Thing = MyThing;
}

impl GuestThing for MyThing {
    fn new(value: u32) -> Self {
        Self(value)
    }

    fn value(&self) -> u32 {
        self.0
    }
}
