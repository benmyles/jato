#![allow(dead_code)]
use std::marker::PhantomData;

pub struct Layer0(String);
macro_rules! layers {
    ($inner:ident;) => {};
    ($inner:ident; $next:ident $(, $rest:ident)*) => {
        pub struct $next(std::sync::Arc<$inner>);
        layers!($next; $($rest),*);
    };
}
layers!(Layer0; A,B,C,D,E,F,G,H,I,J,K,L,M,N,O,P,Q,R,S,T,U,V,W,Layer24);
#[derive(Clone)]
pub struct AppState(std::sync::Arc<Layer24>);

struct State<S>(S);
struct Parts;
trait Extract<S, M> {}
impl<S: Send + Sync> Extract<S, Parts> for State<S> {}

trait Handler<T, S> {}
impl<F, S, M, A> Handler<(M, A), S> for F
where
    F: FnOnce(A),
    A: Extract<S, M>,
    S: Send + Sync,
{
}

struct Router<S>(PhantomData<S>);
fn post<H: Handler<T, S>, T, S>(_: H) -> Router<S> {
    Router(PhantomData)
}
fn endpoint(_: State<AppState>) {}

fn router() -> Router<AppState> {
    post(endpoint)
}
