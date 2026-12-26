use crate::agent::{Agent, Layer};
use crate::config::RetryPolicy;
use crate::types::ChatCtx;
use futures::Stream;
use futures_timer::Delay;
use std::future::Future;

/// Retry layer — retries the Future (connection phase) with exponential backoff.
pub struct RetryLayer {
    pub policy: RetryPolicy,
}

impl RetryLayer {
    pub fn new(max_retries: usize) -> Self {
        let mut policy = RetryPolicy::default();
        policy.max_retries = max_retries;
        Self { policy }
    }

    pub fn with_policy(policy: RetryPolicy) -> Self {
        Self { policy }
    }
}

pub struct RetryAgent<A> {
    inner: A,
    policy: RetryPolicy,
}

impl<A: Agent> Layer<A> for RetryLayer
where
    A::Request: Clone,
    A::Error: std::fmt::Debug,
{
    type Output = RetryAgent<A>;
    fn layer(self, inner: A) -> RetryAgent<A> {
        RetryAgent {
            inner,
            policy: self.policy,
        }
    }
}

impl<A: Agent> Agent for RetryAgent<A>
where
    A::Request: Clone,
    A::Error: std::fmt::Debug,
{
    type Request = A::Request;
    type Response = A::Response;
    type Error = A::Error;

    fn chat(
        &self,
        ctx: ChatCtx,
        req: Self::Request,
    ) -> impl Future<Output = Result<impl Stream<Item = Self::Response>, Self::Error>> {
        let policy = self.policy.clone();
        async move {
            let mut last_err = None;
            for attempt in 0..=policy.max_retries {
                match self.inner.chat(ctx.clone(), req.clone()).await {
                    Ok(stream) => return Ok(stream),
                    Err(e) => {
                        if attempt < policy.max_retries {
                            eprintln!(
                                "[remi] retry {}/{}: {:?}",
                                attempt + 1,
                                policy.max_retries,
                                e
                            );
                            let delay = policy.delay_for_retry(attempt, None);
                            if !delay.is_zero() {
                                Delay::new(delay).await;
                            }
                        }
                        last_err = Some(e);
                    }
                }
            }
            Err(last_err.unwrap())
        }
    }
}
