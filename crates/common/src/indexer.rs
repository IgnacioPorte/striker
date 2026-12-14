//! arkd's indexer (`IndexerService.GetVtxos`) through ark-grpc.

use crate::error::Context;
use crate::Result;
use ark_core::server::GetVtxosRequest;
use ark_core::ArkAddress;
use bitcoin::OutPoint;

/// A virtual coin as the indexer reports it.
pub type Coin = ark_core::server::VirtualTxOutPoint;

pub enum Query<'a> {
    Outpoints(&'a [OutPoint]),
    /// Spendable coins at these addresses.
    Addresses(&'a [ArkAddress]),
}

/// Indexer queries over a (shared) arkd client.
pub struct Indexer {
    client: ark_grpc::Client,
}

impl Indexer {
    pub fn new(client: ark_grpc::Client) -> Self {
        Self { client }
    }

    /// All coins for the outpoints or addresses, in one request.
    pub async fn vtxos(&self, q: Query<'_>) -> Result<Vec<Coin>> {
        let request = match q {
            Query::Outpoints(o) => GetVtxosRequest::new_for_outpoints(o),
            Query::Addresses(a) => GetVtxosRequest::new_for_addresses(a.iter().copied())
                .spendable_only()
                .context("vtxo filter")?,
        };
        Ok(self
            .client
            .list_vtxos(request)
            .await
            .context("indexer GetVtxos")?
            .vtxos)
    }
}
