//! Tor support

use std::convert::TryInto;
use std::path::Path;
use std::time::Duration;

use anyhow::anyhow;
use prost::Message;
use tonic::{
    Streaming,
    transport::{Channel, Uri},
};
use tor_rtcompat::{PreferredRuntime, SleepProviderExt, ToplevelBlockOn};

use transparent::{
    address::{Script, TransparentAddress},
    bundle::{OutPoint, TxOut},
};
use zcash_client_backend::{
    encoding::AddressCodec,
    proto::{
        compact_formats::CompactBlock,
        service::{self, compact_tx_streamer_client::CompactTxStreamerClient},
    },
    tor::{Client, DormantMode},
    wallet::WalletTransparentOutput,
};
use zcash_protocol::{
    TxId,
    consensus::{self, BlockHeight},
    value::Zatoshis,
};
use zcash_script::script;

pub struct TorRuntime {
    runtime: PreferredRuntime,
    client: Client,
}

impl TorRuntime {
    #[tracing::instrument]
    pub(crate) fn create(tor_dir: &Path) -> anyhow::Result<Self> {
        let runtime = PreferredRuntime::create()?;
        let client = runtime.block_on(async {
            Client::create(
                tor_dir,
                // Android apps are run in sandboxes, so we ca rely on them for enforcing
                // that only the app can access its Tor data.
                |permissions: &mut fs_mistrust::MistrustBuilder| {
                    permissions.dangerously_trust_everyone();
                },
            )
            .await
        })?;
        Ok(Self { runtime, client })
    }

    pub(crate) fn runtime(&self) -> &PreferredRuntime {
        &self.runtime
    }

    pub(crate) fn client(&self) -> &Client {
        &self.client
    }

    /// Returns a new isolated `TorClient` handle.
    ///
    /// The two `TorClient`s will share internal state and configuration, but their
    /// streams will never share circuits with one another.
    ///
    /// Use this method when you want separate parts of your program to each have a
    /// `TorClient` handle, but where you don't want their activities to be linkable to
    /// one another over the Tor network.
    ///
    /// Calling this method is usually preferable to creating a completely separate
    /// `TorClient` instance, since it can share its internals with the existing
    /// `TorClient`.
    pub(crate) fn isolated_client(&self) -> Self {
        Self {
            runtime: self.runtime.clone(),
            client: self.client.isolated_client(),
        }
    }

    /// Changes the client's current dormant mode, putting background tasks to sleep or
    /// waking them up as appropriate.
    ///
    /// This can be used to conserve CPU usage if you aren’t planning on using the client
    /// for a while, especially on mobile platforms.
    ///
    /// See the [`ffi::TorDormantMode`] documentation for more details.
    pub(crate) fn set_dormant(&self, mode: DormantMode) {
        self.client.set_dormant(mode);
    }

    /// Connects to the lightwalletd server at the given endpoint.
    ///
    /// Each connection returned by this method is isolated from any other Tor usage.
    pub(crate) fn connect_to_lightwalletd(&self, endpoint: Uri) -> anyhow::Result<LwdConn> {
        let Self { runtime, client } = self.isolated_client();

        // `allow_onion_services` used to be inferred internally by `zcash_client_backend` from
        // the endpoint host; it's now an explicit caller decision (upstream commit 6721534b76),
        // so re-derive the same `.onion` check here to keep supporting custom onion lightwalletd
        // servers without changing this method's signature.
        let allow_onion_services = endpoint
            .host()
            .map(|h| h.ends_with(".onion"))
            .unwrap_or(false);

        let conn = runtime.block_on(async {
            client
                .connect_to_lightwalletd(endpoint, allow_onion_services)
                .await
        })?;

        Ok(LwdConn {
            runtime,
            _client: client,
            conn,
        })
    }
}

pub struct LwdConn {
    conn: CompactTxStreamerClient<Channel>,
    _client: Client,
    runtime: PreferredRuntime,
}

impl LwdConn {
    /// Returns information about this lightwalletd instance and the blockchain.
    pub(crate) fn get_lightd_info(&mut self) -> anyhow::Result<service::LightdInfo> {
        Ok(self
            .runtime
            .clone()
            .block_on(async { self.conn.get_lightd_info(service::Empty {}).await })?
            .into_inner())
    }

    /// Fetches the height and hash of the block at the tip of the best chain.
    pub(crate) fn get_latest_block(&mut self) -> anyhow::Result<service::BlockId> {
        Ok(self
            .runtime
            .clone()
            .block_on(async { self.conn.get_latest_block(service::ChainSpec {}).await })?
            .into_inner())
    }

    /// Fetches the transaction with the given ID.
    pub(crate) fn get_transaction(&mut self, txid: TxId) -> anyhow::Result<(Vec<u8>, u64)> {
        let request = service::TxFilter {
            hash: txid.as_ref().to_vec(),
            ..Default::default()
        };

        let response = self
            .runtime
            .clone()
            .block_on(async { self.conn.get_transaction(request).await })?
            .into_inner();

        Ok((response.data, response.height))
    }

    /// Submits a transaction to the Zcash network.
    pub(crate) fn send_transaction(&mut self, tx_bytes: Vec<u8>) -> anyhow::Result<()> {
        let request = service::RawTransaction {
            data: tx_bytes,
            ..Default::default()
        };

        let response = self
            .runtime
            .clone()
            .block_on(async { self.conn.send_transaction(request).await })?
            .into_inner();

        if response.error_code == 0 {
            Ok(())
        } else {
            Err(anyhow!(
                "Failed to submit transaction ({}): {}",
                response.error_code,
                response.error_message
            ))
        }
    }

    /// Calls the given closure with UTXOS corresponding to the given t-address within the given
    /// block range.
    pub(crate) fn with_taddress_utxos<AccountId>(
        &mut self,
        params: &impl consensus::Parameters,
        address: TransparentAddress,
        start: Option<BlockHeight>,
        limit: Option<u32>,
        mut f: impl FnMut(WalletTransparentOutput<AccountId>) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let request = service::GetAddressUtxosArg {
            addresses: vec![address.encode(params)],
            start_height: start.map_or(0, u64::from),
            max_entries: limit.unwrap_or(0),
        };

        self.runtime.clone().block_on(async {
            let mut utxos = self
                .conn
                .get_address_utxos_stream(request)
                .await?
                .into_inner();

            while let Some(result) = utxos.message().await? {
                f(WalletTransparentOutput::from_parts(
                    OutPoint::new(result.txid[..].try_into()?, result.index.try_into()?),
                    TxOut::new(
                        Zatoshis::from_nonnegative_i64(result.value_zat)?,
                        Script(script::Code(result.script)),
                    ),
                    Some(BlockHeight::from(u32::try_from(result.height)?)),
                    // Account attribution isn't known at this raw address-level lightwalletd
                    // lookup — the caller resolves/attaches it when persisting the output.
                    None,
                    None,
                    None,
                )
                .ok_or(anyhow!(
                    "Received UTXO that doesn't correspond to a valid P2PKH or P2SH address"
                ))?)?;
            }

            Ok(())
        })
    }

    /// Calls the given closure with the transactions corresponding to the given t-address
    /// within the given block range, and the height of the main-chain block they are
    /// mined in (if any).
    pub(crate) fn with_taddress_transactions(
        &mut self,
        params: &impl consensus::Parameters,
        address: TransparentAddress,
        start: BlockHeight,
        end: Option<BlockHeight>,
        mut f: impl FnMut(Vec<u8>, Option<BlockHeight>) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let request = service::TransparentAddressBlockFilter {
            address: address.encode(params),
            range: Some(service::BlockRange {
                start: Some(service::BlockId {
                    height: u32::from(start).into(),
                    ..Default::default()
                }),
                end: end.map(|height| service::BlockId {
                    height: u32::from(height).into(),
                    ..Default::default()
                }),
                pool_types: vec![],
            }),
        };

        self.runtime.clone().block_on(async {
            let mut txs = self.conn.get_taddress_txids(request).await?.into_inner();

            while let Some(tx) = txs.message().await? {
                let mined_height = match tx.height {
                    0 => None,
                    // TODO: Represent "not in main chain".
                    0xffff_ffff_ffff_ffff => None,
                    h => Some(BlockHeight::from_u32(h.try_into()?)),
                };

                f(tx.data, mined_height)?;
            }

            Ok(())
        })
    }

    /// Fetches the note commitment tree state corresponding to the given block.
    pub(crate) fn get_tree_state(
        &mut self,
        height: BlockHeight,
    ) -> anyhow::Result<service::TreeState> {
        let request = service::BlockId {
            height: u32::from(height).into(),
            ..Default::default()
        };

        Ok(self
            .runtime
            .clone()
            .block_on(async { self.conn.get_tree_state(request).await })?
            .into_inner())
    }
}

/// How long a Tor stream waits for the server to start it or to send its next message before it fails: the
/// deadline of the direct client's streaming calls (`LightWalletClientImpl.streamingRequestTimeout`).
const STREAM_TIMEOUT: Duration = Duration::from_secs(90);

/// The server-streaming lightwalletd calls the SDK also makes directly. With Tor on, the SDK makes them through
/// [`LwdConn::open_stream`] instead (ZC-3069). The numbers are part of the JNI interface
/// (`TorWalletClient.STREAM_*` on the Kotlin side).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StreamMethod {
    /// `GetBlockRange(BlockRange)`
    BlockRange = 0,
    /// `GetAddressUtxosStream(GetAddressUtxosArg)`
    AddressUtxos = 1,
    /// `GetTaddressTxids(TransparentAddressBlockFilter)`, as the direct client calls it
    TaddressTransactions = 2,
    /// `GetSubtreeRoots(GetSubtreeRootsArg)`
    SubtreeRoots = 3,
    /// `GetMempoolStream(Empty)`
    Mempool = 4,
}

impl TryFrom<i32> for StreamMethod {
    type Error = anyhow::Error;

    fn try_from(value: i32) -> anyhow::Result<Self> {
        match value {
            0 => Ok(Self::BlockRange),
            1 => Ok(Self::AddressUtxos),
            2 => Ok(Self::TaddressTransactions),
            3 => Ok(Self::SubtreeRoots),
            4 => Ok(Self::Mempool),
            _ => Err(anyhow!("Unknown lightwalletd stream method {value}")),
        }
    }
}

enum StreamKind {
    Blocks(Streaming<CompactBlock>),
    Utxos(Streaming<service::GetAddressUtxosReply>),
    RawTransactions(Streaming<service::RawTransaction>),
    SubtreeRoots(Streaming<service::SubtreeRoot>),
}

/// The error of a stream, with the gRPC status of the server when there is one, so that the Kotlin side can
/// tell a server's answer (for example "this pool is not supported") from a failure of the Tor connection.
fn status_error(status: tonic::Status) -> anyhow::Error {
    anyhow!(
        "lightwalletd status {}: {}",
        status.code() as i32,
        status.message()
    )
}

fn timeout_error(what: &str) -> anyhow::Error {
    anyhow!(
        "lightwalletd status {}: {what} timed out after {} s over Tor",
        tonic::Code::DeadlineExceeded as i32,
        STREAM_TIMEOUT.as_secs()
    )
}

/// One server-streaming lightwalletd call over Tor, read one message at a time with [`LwdStream::next_message`].
///
/// The stream holds its own handle to the Tor client and the runtime, so it stays valid if the [`LwdConn`] it was
/// opened on is freed first.
pub struct LwdStream {
    stream: StreamKind,
    _client: Client,
    runtime: PreferredRuntime,
}

impl LwdStream {
    /// Returns the next message of the stream, protobuf-encoded, or `None` when the server has ended the stream.
    pub(crate) fn next_message(&mut self) -> anyhow::Result<Option<Vec<u8>>> {
        let runtime = self.runtime.clone();
        let stream = &mut self.stream;
        runtime.clone().block_on(async move {
            let next = async {
                match stream {
                    StreamKind::Blocks(s) => s.message().await.map(|m| m.map(|m| m.encode_to_vec())),
                    StreamKind::Utxos(s) => s.message().await.map(|m| m.map(|m| m.encode_to_vec())),
                    StreamKind::RawTransactions(s) => {
                        s.message().await.map(|m| m.map(|m| m.encode_to_vec()))
                    }
                    StreamKind::SubtreeRoots(s) => {
                        s.message().await.map(|m| m.map(|m| m.encode_to_vec()))
                    }
                }
            };
            match runtime.timeout(STREAM_TIMEOUT, next).await {
                Ok(result) => result.map_err(status_error),
                Err(_) => Err(timeout_error("the next stream message")),
            }
        })
    }
}

impl LwdConn {
    /// Starts the server-streaming call `method` with the protobuf-encoded `request` (the request message the
    /// direct client would send) over this Tor connection.
    pub(crate) fn open_stream(
        &mut self,
        method: StreamMethod,
        request: &[u8],
    ) -> anyhow::Result<LwdStream> {
        let runtime = self.runtime.clone();
        let conn = &mut self.conn;
        let stream = runtime.clone().block_on(async move {
            let open = async {
                Ok::<_, tonic::Status>(match method {
                    StreamMethod::BlockRange => StreamKind::Blocks(
                        conn.get_block_range(decode::<service::BlockRange>(request)?)
                            .await?
                            .into_inner(),
                    ),
                    StreamMethod::AddressUtxos => StreamKind::Utxos(
                        conn.get_address_utxos_stream(decode::<service::GetAddressUtxosArg>(
                            request,
                        )?)
                        .await?
                        .into_inner(),
                    ),
                    StreamMethod::TaddressTransactions => StreamKind::RawTransactions(
                        conn.get_taddress_txids(decode::<service::TransparentAddressBlockFilter>(
                            request,
                        )?)
                        .await?
                        .into_inner(),
                    ),
                    StreamMethod::SubtreeRoots => StreamKind::SubtreeRoots(
                        conn.get_subtree_roots(decode::<service::GetSubtreeRootsArg>(request)?)
                            .await?
                            .into_inner(),
                    ),
                    StreamMethod::Mempool => StreamKind::RawTransactions(
                        conn.get_mempool_stream(decode::<service::Empty>(request)?)
                            .await?
                            .into_inner(),
                    ),
                })
            };
            match runtime.timeout(STREAM_TIMEOUT, open).await {
                Ok(result) => result.map_err(status_error),
                Err(_) => Err(timeout_error("starting the stream")),
            }
        })?;

        Ok(LwdStream {
            stream,
            _client: self._client.clone(),
            runtime: self.runtime.clone(),
        })
    }
}

/// Decodes a request message the Kotlin side encoded; a malformed request is the caller's error.
fn decode<M: Message + Default>(request: &[u8]) -> Result<M, tonic::Status> {
    M::decode(request).map_err(|e| tonic::Status::invalid_argument(format!("invalid request: {e}")))
}

#[cfg(test)]
mod stream_tests {
    use super::*;

    #[test]
    fn stream_method_numbers_are_the_kotlin_constants() {
        // TorWalletClient.STREAM_BLOCK_RANGE .. STREAM_MEMPOOL
        for (n, m) in [
            (0, StreamMethod::BlockRange),
            (1, StreamMethod::AddressUtxos),
            (2, StreamMethod::TaddressTransactions),
            (3, StreamMethod::SubtreeRoots),
            (4, StreamMethod::Mempool),
        ] {
            assert_eq!(StreamMethod::try_from(n).unwrap(), m);
            assert_eq!(m as i32, n);
        }
        assert!(StreamMethod::try_from(5).is_err());
        assert!(StreamMethod::try_from(-1).is_err());
    }

    #[test]
    fn requests_decode_as_the_direct_client_encodes_them() {
        // GetSubtreeRootsArg { startIndex = 7, shieldedProtocol = orchard (1), maxEntries = 0 }, as protobuf-java
        // encodes it: field 1 varint 7, field 2 varint 1 (field 3 is 0 and is not written).
        let arg: service::GetSubtreeRootsArg = decode(&[0x08, 0x07, 0x10, 0x01]).unwrap();
        assert_eq!(arg.start_index, 7);
        assert_eq!(arg.shielded_protocol, service::ShieldedProtocol::Orchard as i32);
        assert_eq!(arg.max_entries, 0);

        // BlockRange { start { height 3600000 }, end { height 3600009 } } with no pool types, like toBlockRange().
        let range = service::BlockRange {
            start: Some(service::BlockId { height: 3_600_000, hash: vec![] }),
            end: Some(service::BlockId { height: 3_600_009, hash: vec![] }),
            pool_types: vec![],
        };
        let decoded: service::BlockRange = decode(&range.encode_to_vec()).unwrap();
        assert_eq!(decoded, range);

        // The empty message of the mempool stream.
        let _: service::Empty = decode(&[]).unwrap();
        // A truncated message is the caller's error, not a panic.
        let err = decode::<service::BlockRange>(&[0x0a, 0x05, 0x08]).unwrap_err();
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
    }

    #[test]
    fn errors_carry_the_grpc_status_code_for_the_kotlin_side() {
        let e = status_error(tonic::Status::unimplemented("unrecognized shielded protocol"));
        assert_eq!(e.to_string(), "lightwalletd status 12: unrecognized shielded protocol");
        let e = timeout_error("the next stream message");
        assert!(e.to_string().starts_with("lightwalletd status 4: "), "{e}");
    }
}
