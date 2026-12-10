use std::sync::atomic::{AtomicU32, Ordering};

use super::{TRIES, Unavailable, again};

#[tokio::test]
async fn a_store_that_answers_again_is_asked_again_and_one_that_does_not_stops_the_start() {
    // It does not answer twice, and then does: the answer is taken.
    let asked = AtomicU32::new(0);
    let answered = again(|| async {
        match asked.fetch_add(1, Ordering::SeqCst) {
            0 | 1 => Err(Unavailable::new("no answer".into())),
            _ => Ok(7),
        }
    })
    .await;
    assert_eq!((answered.unwrap(), asked.load(Ordering::SeqCst)), (7, 3));
    // It never answers: asked a few times, no more, and then its failure is the answer.
    let asked = AtomicU32::new(0);
    let answered = again(|| async {
        asked.fetch_add(1, Ordering::SeqCst);
        Err::<u32, _>(Unavailable::new("no answer".into()))
    })
    .await;
    assert_eq!(answered.unwrap_err().0, "no answer");
    assert_eq!(asked.load(Ordering::SeqCst), TRIES);
}
