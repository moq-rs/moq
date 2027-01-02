//! What the compiler refuses about the modes of a session.
//!
//! Only tests in the documentation can show that. They cannot say which error they expect, so each
//! one has a twin that compiles, and that differs only in the wrong place.

macro_rules! compiles {
    ($($name:ident: $code:literal;)*) => { $(
        #[doc = concat!(
            "```no_run\n# #![allow(unused)]\n",
            "use std::{net::SocketAddr, sync::Arc};\n",
            "use moqt::{Config, Connection, Error, MoQTSession, Runtime, Transport};\n",
            "use moqt::proto::{Command, TrackData, code::*, message::*};\n",
            "use moqt::mode::{Endpoint, Mode, Relay};\n",
            "struct Other;\ntrait Mine {}\nfn can_be_cloned<T: Clone>() {}\n",
            $code, "\n```"
        )]
        struct $name;
    )* };
}

macro_rules! refused {
    ($($name:ident: $good:literal, but not $bad:literal;)*) => {
        compiles! { $($name: $good;)* }
        mod refused { $(
            #[doc = concat!(
                "```compile_fail\n# #![allow(unused)]\n",
                "use std::{net::SocketAddr, sync::Arc};\n",
                "use moqt::{Config, Connection, Error, MoQTSession, Runtime, Transport};\n",
                "use moqt::proto::{Command, TrackData, code::*, message::*};\n",
                "use moqt::mode::{Endpoint, Mode, Relay};\n",
                "struct Other;\ntrait Mine {}\nfn can_be_cloned<T: Clone>() {}\n",
                $bad, "\n```"
            )]
            struct $name;
        )* }
    };
}

refused! {
    AnotherMode: "fn f(_: MoQTSession<Endpoint>) {}", but not "fn f(_: MoQTSession<Other>) {}";
    AModeOfOnesOwn: "impl Mine for Other {}", but not "impl Mode for Other {}";

    Next: "async fn f(s: MoQTSession<Relay>) { s.next().await; }",
        but not "async fn f(s: MoQTSession<Endpoint>) { s.next().await; }";
    TryNext: "fn f(s: MoQTSession<Relay>) { s.try_next(); }",
        but not "fn f(s: MoQTSession<Endpoint>) { s.try_next(); }";
    HandleEvent: "fn f(s: MoQTSession<Relay>, c: Command) { s.handle_event(c); }",
        but not "fn f(s: MoQTSession<Endpoint>, c: Command) { s.handle_event(c); }";
    HandleWrite: "fn f(s: MoQTSession<Relay>, d: TrackData) { s.handle_write(d); }",
        but not "fn f(s: MoQTSession<Endpoint>, d: TrackData) { s.handle_write(d); }";

    Subscribe: "fn f(s: MoQTSession<Endpoint>, r: SubscribeRequest) { s.subscribe(r); }",
        but not "fn f(s: MoQTSession<Relay>, r: SubscribeRequest) { s.subscribe(r); }";
    Publish: "fn f(s: MoQTSession<Endpoint>, r: PublishRequest) { s.publish(r); }",
        but not "fn f(s: MoQTSession<Relay>, r: PublishRequest) { s.publish(r); }";
    FetchObjects: "fn f(s: MoQTSession<Endpoint>, r: Fetch) { s.fetch(r); }",
        but not "fn f(s: MoQTSession<Relay>, r: Fetch) { s.fetch(r); }";
    Status: "fn f(s: MoQTSession<Endpoint>, r: TrackStatus) { s.track_status(r); }",
        but not "fn f(s: MoQTSession<Relay>, r: TrackStatus) { s.track_status(r); }";
    Namespace: "fn f(s: MoQTSession<Endpoint>, r: PublishNamespace) { s.publish_namespace(r); }",
        but not "fn f(s: MoQTSession<Relay>, r: PublishNamespace) { s.publish_namespace(r); }";
    Namespaces:
        "fn f(s: MoQTSession<Endpoint>, r: SubscribeNamespace) { s.subscribe_namespace(r); }",
        but not "fn f(s: MoQTSession<Relay>, r: SubscribeNamespace) { s.subscribe_namespace(r); }";
    Tracks: "fn f(s: MoQTSession<Endpoint>, r: SubscribeTracks) { s.subscribe_tracks(r); }",
        but not "fn f(s: MoQTSession<Relay>, r: SubscribeTracks) { s.subscribe_tracks(r); }";
    NextRequest: "fn f(s: MoQTSession<Endpoint>) { s.next_request(); }",
        but not "fn f(s: MoQTSession<Relay>) { s.next_request(); }";
    NextEvent: "fn f(s: MoQTSession<Endpoint>) { s.next_event(); }",
        but not "fn f(s: MoQTSession<Relay>) { s.next_event(); }";

    AClone: "fn f() { can_be_cloned::<MoQTSession<Endpoint>>(); }",
        but not "fn f() { can_be_cloned::<MoQTSession<Relay>>(); }";
    ToARelay: "fn f(s: MoQTSession<Relay>) -> MoQTSession<Relay> { s.into() }",
        but not "fn f(s: MoQTSession<Endpoint>) -> MoQTSession<Relay> { s.into() }";
    ToAnEndpoint: "fn f(s: MoQTSession<Endpoint>) -> MoQTSession<Endpoint> { s.into() }",
        but not "fn f(s: MoQTSession<Relay>) -> MoQTSession<Endpoint> { s.into() }";

    // The documentation of `MoQTSession` says so.
    NoMode:
        "async fn f(r: Arc<dyn Runtime>, c: Box<dyn Connection>) {
            let session: MoQTSession = MoQTSession::accept(r, c, Config::default()).await.unwrap();
        }",
        but not "async fn f(r: Arc<dyn Runtime>, c: Box<dyn Connection>) {
            let session = MoQTSession::accept(r, c, Config::default()).await.unwrap();
        }";
}

compiles! {
    Constructors: "
        async fn accept(r: Arc<dyn Runtime>, one: Box<dyn Connection>, two: Box<dyn Connection>) {
            let (a, b) = (Config::default(), Config::default());
            MoQTSession::<Endpoint>::accept(r.clone(), one, a).await.unwrap();
            MoQTSession::<Relay>::accept(r, two, b).await.unwrap();
        }
        async fn connect(r: Arc<dyn Runtime>, t: &dyn Transport, addr: SocketAddr) {
            let (a, b) = (Config::default(), Config::default());
            MoQTSession::<Endpoint>::connect(r.clone(), t, addr, \"moqt://a\", a).await.unwrap();
            MoQTSession::<Relay>::connect(r, t, addr, \"moqt://a\", b).await.unwrap();
        }";
    FromTheArgument: "
        async fn run(session: MoQTSession<Relay>) {}
        async fn f(r: Arc<dyn Runtime>, c: Box<dyn Connection>) {
            run(MoQTSession::accept(r, c, Config::default()).await.unwrap()).await;
        }";
    InAnyMode: "
        async fn f<M: Mode>(s: MoQTSession<M>) -> Result<(), Error> {
            fn can_move<T: Send + Sync + std::fmt::Debug + 'static>(_: &T) {}
            can_move(&s);
            (s.version(), s.peer_setup(), s.is_closed());
            s.close_with(SessionCloseErrorCode::NO_ERROR, \"\").await;
            s.close().await;
            s.goaway(Goaway::default()).await?;
            s.drain().await
        }";
}
