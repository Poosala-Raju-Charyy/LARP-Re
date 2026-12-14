        &self,
        shadow: &std::sync::Arc<crate::shadow::Shadow>,
        read: Option<(usize, usize)>,
    ) -> bool {
        let copy = std::sync::Arc::as_ptr(shadow) as usize;
        // (A copy is its own line of memory at least: the bits above 6.)
        let slot = (copy >> 6) % HELD_LATELY;
        let lately = &self.held_lately[slot];
        let read_lately = &self.held_read_lately[slot];
        let copy_cached = lately.load(Ordering::Relaxed) == copy;
        // The range snapshot belongs to this copy; avoid four atomic loads on a copy miss.
        let read_cached = copy_cached
            && read.is_some_and(|(from, to)| read_lately.matches(copy, from, to));
        let first = if copy_cached && (read.is_none() || read_cached) {
            false
        } else {
            let mut deferred = self.deferred();