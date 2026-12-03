pub struct LookaheadCache<'a> {
    _phantom: std::marker::PhantomData<&'a ()>,
}

impl<'a> LookaheadCache<'a> {
    pub fn new() -> Self {
        Self { _phantom: std::marker::PhantomData }
    }
}
