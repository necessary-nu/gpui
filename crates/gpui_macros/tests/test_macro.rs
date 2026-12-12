use gpui::TestAppContext;
use std::sync::atomic::{AtomicUsize, Ordering};

#[gpui::test]
#[should_panic(expected = "non-zero status code")]
fn returning_err_fails_a_test(_cx: &mut TestAppContext) -> Result<(), String> {
    Err("the test failed".into())
}

#[gpui::test]
#[should_panic(expected = "non-zero status code")]
async fn returning_err_fails_an_async_test(_cx: &mut TestAppContext) -> Result<(), String> {
    Err("the test failed".into())
}

#[gpui::test]
fn returning_ok_passes_a_test(_cx: &mut TestAppContext) -> Result<(), String> {
    Ok(())
}

#[gpui::test]
async fn returning_ok_passes_an_async_test(_cx: &mut TestAppContext) -> Result<(), String> {
    Ok(())
}

static ATTEMPTS: AtomicUsize = AtomicUsize::new(0);

#[gpui::test(retries = 2)]
fn returning_err_retries_the_test(_cx: &mut TestAppContext) -> Result<(), String> {
    let attempt = ATTEMPTS.fetch_add(1, Ordering::SeqCst);
    if attempt < 2 {
        return Err(format!("attempt {attempt} failed"));
    }
    Ok(())
}
