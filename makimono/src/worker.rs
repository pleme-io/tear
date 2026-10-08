use std::thread::{self, JoinHandle};

#[derive(Default)]
pub(crate) struct Worker {
    handle: Option<JoinHandle<()>>,
    refused: bool,
}

impl Worker {
    pub(crate) fn running<B>(
        &mut self,
        name: &str,
        fallback: &str,
        body: impl FnOnce() -> B,
    ) -> bool
    where
        B: FnOnce() + Send + 'static,
    {
        if self.handle.is_some() {
            return true;
        }
        if self.refused {
            return false;
        }
        match thread::Builder::new().name(name.into()).spawn(body()) {
            Ok(h) => {
                self.handle = Some(h);
                true
            }
            Err(e) => {
                self.refused = true;
                tracing::warn!(thread = name, error = %e, "makimono: a worker thread could not start; {fallback}");
                eprintln!("makimono: the {name} thread could not start ({e}); {fallback}");
                false
            }
        }
    }

    pub(crate) const fn started(&self) -> bool {
        self.handle.is_some()
    }

    pub(crate) const fn refused(&self) -> bool {
        self.refused
    }

    pub(crate) fn join(&mut self) -> bool {
        match self.handle.take() {
            Some(h) => {
                let _ = h.join();
                true
            }
            None => false,
        }
    }

    #[cfg(test)]
    pub(crate) fn refuse(&mut self) {
        self.refused = true;
    }
}
