//! A guard that runs SQL on the test database when it drops. A schema or a role that a test
//! creates is removed when an assertion fails too.

use tokio::runtime::{Handle, RuntimeFlavor};

use super::{pool, run};

/// Runs its statements, in order, on the test database when it drops. The test waits for them, so
/// its runtime needs a second thread: there a connection that is being cleared gives up its locks.
pub struct Cleanup {
    url: String,
    statements: Vec<String>,
}

impl Cleanup {
    /// Runs `statements` on the test database at `url` when the guard drops.
    ///
    /// # Panics
    /// When the test is not a `#[tokio::test(flavor = "multi_thread")]`.
    pub fn new(url: &str, statements: Vec<String>) -> Self {
        assert_eq!(
            Handle::current().runtime_flavor(),
            RuntimeFlavor::MultiThread,
            "a test with a cleanup needs the runtime with more threads"
        );
        Self {
            url: url.to_owned(),
            statements,
        }
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        let url = std::mem::take(&mut self.url);
        let statements = std::mem::take(&mut self.statements);
        // The test's runtime may be busy or already ending, so the statements run on a thread with
        // a runtime of their own.
        let outcome = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a runtime for the cleanup");
            runtime.block_on(async {
                let pool = pool(&url);
                for statement in &statements {
                    run(&pool, statement).await;
                }
            });
        })
        .join();
        // A failed cleanup fails the test. While a test is already failing, the panic message of
        // the cleanup is printed and the first failure stays the one that is reported.
        if let Err(panic) = outcome
            && !std::thread::panicking()
        {
            std::panic::resume_unwind(panic);
        }
    }
}
