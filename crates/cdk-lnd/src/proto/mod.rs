/// LND `lnrpc` protobuf definitions and gRPC client types.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::restriction,
    clippy::nursery,
    missing_docs,
    rustdoc::bare_urls,
    rustdoc::broken_intra_doc_links,
    rustdoc::invalid_html_tags,
    dead_code
)]
pub mod lnrpc {
    tonic::include_proto!("lnrpc");
}

/// LND `routerrpc` protobuf definitions and gRPC client types.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::restriction,
    clippy::nursery,
    missing_docs,
    rustdoc::bare_urls,
    rustdoc::broken_intra_doc_links,
    rustdoc::invalid_html_tags,
    dead_code
)]
pub mod routerrpc {
    tonic::include_proto!("routerrpc");
}
