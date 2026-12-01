package cash.z.ecc.android.sdk.block.processor

import cash.z.ecc.android.sdk.internal.SaplingParamFetcher
import cash.z.ecc.android.sdk.internal.TypesafeBackend
import cash.z.ecc.android.sdk.internal.block.CompactBlockDownloader
import cash.z.ecc.android.sdk.internal.model.BlockBatch
import cash.z.ecc.android.sdk.internal.model.OutputStatusFilter
import cash.z.ecc.android.sdk.internal.model.TransactionDataRequest
import cash.z.ecc.android.sdk.internal.model.TransactionStatusFilter
import cash.z.ecc.android.sdk.internal.repository.CompactBlockRepository
import cash.z.ecc.android.sdk.internal.repository.DerivedDataRepository
import cash.z.ecc.android.sdk.internal.transaction.OutboundTransactionManager
import cash.z.ecc.android.sdk.internal.transaction.PendingSubmitPlanStore
import cash.z.ecc.android.sdk.internal.transaction.SubmitPlanExecutor
import cash.z.ecc.android.sdk.internal.transaction.TransactionSubmitter
import cash.z.ecc.android.sdk.model.Account
import cash.z.ecc.android.sdk.model.BlockHeight
import cash.z.ecc.android.sdk.model.SdkFlags
import cash.z.ecc.android.sdk.model.ZcashNetwork
import co.electriccoin.lightwallet.client.CombinedWalletClient
import co.electriccoin.lightwallet.client.ServiceMode
import co.electriccoin.lightwallet.client.model.BlockHeightUnsafe
import co.electriccoin.lightwallet.client.model.CompactBlockUnsafe
import co.electriccoin.lightwallet.client.model.GetAddressUtxosReplyUnsafe
import co.electriccoin.lightwallet.client.model.RawTransactionUnsafe
import co.electriccoin.lightwallet.client.model.Response
import co.electriccoin.lightwallet.client.model.ShieldedProtocolEnum
import co.electriccoin.lightwallet.client.model.SubtreeRootUnsafe
import co.electriccoin.lightwallet.client.model.TreeStateUnsafe
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.emptyFlow
import kotlinx.coroutines.flow.toList
import kotlinx.coroutines.launch
import kotlinx.coroutines.test.advanceUntilIdle
import kotlinx.coroutines.test.runTest
import org.mockito.Mockito.mock
import org.mockito.stubbing.Answer
import java.util.Collections
import kotlin.reflect.full.callSuspend
import kotlin.reflect.full.declaredMemberFunctions
import kotlin.reflect.jvm.isAccessible
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertTrue

/**
 * ZC-3069 (Fable review of fork .4): with Tor on, `CompactBlockProcessor` still made six lightwalletd calls with
 * `ServiceMode.Direct` — the mempool stream, the UTXO fetch that sends the wallet's transparent addresses, the
 * subtree roots, the block download, the tree state and the transparent-address transaction fetch — so the server
 * saw the user's IP address next to the transparent addresses. With Tor on, every call the processor makes must
 * go through Tor (any service mode other than `Direct`); with Tor off, these calls stay direct.
 *
 * The client below sits where `CombinedWalletClientImpl` sits in the app: it is the layer that opens a direct gRPC
 * connection for `ServiceMode.Direct` and a Tor connection for every other mode, so recording the mode of each call
 * records whether a direct connection would have been opened.
 */
@OptIn(ExperimentalCoroutinesApi::class)
class CompactBlockProcessorTorTest {
    private class RecordingClient : CombinedWalletClient by mock(CombinedWalletClient::class.java) {
        val calls: MutableList<String> = Collections.synchronizedList(mutableListOf())

        private fun record(
            name: String,
            serviceMode: ServiceMode
        ) {
            calls += "$name ${serviceMode.label()}"
        }

        override suspend fun getBlockRange(
            heightRange: ClosedRange<BlockHeightUnsafe>,
            serviceMode: ServiceMode
        ): Flow<Response<CompactBlockUnsafe>> = emptyFlow<Response<CompactBlockUnsafe>>().also {
            record("getBlockRange", serviceMode)
        }

        override suspend fun fetchUtxos(
            tAddresses: List<String>,
            startHeight: BlockHeightUnsafe,
            serviceMode: ServiceMode
        ): Flow<Response<GetAddressUtxosReplyUnsafe>> = emptyFlow<Response<GetAddressUtxosReplyUnsafe>>().also {
            record("fetchUtxos", serviceMode)
        }

        override suspend fun getTAddressTransactions(
            tAddress: String,
            blockHeightRange: ClosedRange<BlockHeightUnsafe>,
            serviceMode: ServiceMode
        ): Flow<Response<RawTransactionUnsafe>> = emptyFlow<Response<RawTransactionUnsafe>>().also {
            record("getTAddressTransactions", serviceMode)
        }

        override suspend fun getSubtreeRoots(
            startIndex: UInt,
            shieldedProtocol: ShieldedProtocolEnum,
            maxEntries: UInt,
            serviceMode: ServiceMode
        ): Flow<Response<SubtreeRootUnsafe>> = emptyFlow<Response<SubtreeRootUnsafe>>().also {
            record("getSubtreeRoots $shieldedProtocol", serviceMode)
        }

        override suspend fun observeMempool(serviceMode: ServiceMode): Flow<Response<RawTransactionUnsafe>> =
            emptyFlow<Response<RawTransactionUnsafe>>().also { record("observeMempool", serviceMode) }

        override suspend fun getTreeState(
            height: BlockHeightUnsafe,
            serviceMode: ServiceMode
        ): Response<TreeStateUnsafe> {
            record("getTreeState", serviceMode)
            return Response.Success(TreeStateUnsafe(ByteArray(0)))
        }

        override suspend fun dispose() = Unit
    }

    private class Fixture(
        isTorEnabled: Boolean
    ) {
        val client = RecordingClient()

        private val repository: CompactBlockRepository =
            mock(
                CompactBlockRepository::class.java,
                Answer<Any?> { invocation ->
                    when (invocation.method.name) {
                        "write" -> emptyList<Any>()
                        else -> null
                    }
                }
            )

        private val backend: TypesafeBackend =
            mock(
                TypesafeBackend::class.java,
                Answer<Any?> { invocation ->
                    when (invocation.method.name) {
                        "getNetwork" -> ZcashNetwork.Mainnet
                        "listTransparentReceivers" -> listOf(T_ADDRESS)
                        else -> null
                    }
                }
            )

        val downloader = CompactBlockDownloader(client, repository)

        val processor =
            CompactBlockProcessor(
                backend = backend,
                downloader = downloader,
                minimumHeight = ZcashNetwork.Mainnet.saplingActivationHeight,
                repository = mock(DerivedDataRepository::class.java),
                txManager = mock(OutboundTransactionManager::class.java),
                sdkFlags = SdkFlags(isTorEnabled = isTorEnabled, isExchangeRateEnabled = false),
                saplingParamFetcher = mock(SaplingParamFetcher::class.java),
                pendingSubmitPlanStore = PendingSubmitPlanStore(),
                submitPlanExecutor = SubmitPlanExecutor(mock(TransactionSubmitter::class.java))
            )
    }

    /** Runs every network step of the processor once and returns the calls its client received. */
    private fun callsOfEveryStep(isTorEnabled: Boolean): List<String> {
        val fixture = Fixture(isTorEnabled)
        val processor = fixture.processor
        runTest {
            // Sync: subtree roots, then a batch of blocks with the tree state below it.
            processor.getSubtreeRoots(
                downloader = fixture.downloader,
                saplingStartIndex = 0u,
                orchardStartIndex = 0u,
                ironwoodStartIndex = 0u
            )
            processor.downloadBatchOfBlocks(
                downloader = fixture.downloader,
                batch = BlockBatch(order = 1, range = BlockHeight(BATCH_START)..BlockHeight(BATCH_END), size = 10)
            )

            // Transparent receivers: UTXOs (sends the wallet's t-addresses) and the t-address transaction history.
            processor.refreshUtxos(mock(Account::class.java), BlockHeight(BATCH_START))
            processor.transparentAddressTransactions(
                TransactionDataRequest.TransactionsInvolvingAddress(
                    address = T_ADDRESS,
                    startHeight = BlockHeight(BATCH_START),
                    endHeight = BlockHeight(BATCH_END),
                    requestAt = null,
                    txStatusFilter = TransactionStatusFilter.All,
                    outputStatusFilter = OutputStatusFilter.All
                ),
                fixture.downloader
            ).toList()

            // The mempool observer runs until the processor stops; record its first call, then stop it.
            val mempool = launch { processor.startObservingMempool() }
            advanceUntilIdle()
            mempool.cancel()
        }
        return fixture.client.calls.toList()
    }

    @Test
    fun `with Tor on no processor call opens a direct connection`() {
        val calls = callsOfEveryStep(isTorEnabled = true)
        assertEquals(EVERY_STEP, calls.map { it.substringBeforeLast(' ') }.distinct().sorted(), "$calls")
        val direct = calls.filter { it.endsWith(" Direct") }
        assertEquals(emptyList(), direct, "direct calls with Tor on: $calls")
    }

    @Test
    fun `with Tor off the processor calls stay direct`() {
        val calls = callsOfEveryStep(isTorEnabled = false)
        assertEquals(EVERY_STEP, calls.map { it.substringBeforeLast(' ') }.distinct().sorted(), "$calls")
        assertTrue(calls.all { it.endsWith(" Direct") }, "non-direct calls with Tor off: $calls")
    }

    private suspend fun CompactBlockProcessor.transparentAddressTransactions(
        request: TransactionDataRequest.TransactionsInvolvingAddress,
        downloader: CompactBlockDownloader
    ): Flow<RawTransactionUnsafe> {
        val function =
            CompactBlockProcessor::class
                .declaredMemberFunctions
                .single { it.name == "getTransparentAddressTransactions" }
        function.isAccessible = true
        @Suppress("UNCHECKED_CAST")
        return function.callSuspend(this, request, downloader) as Flow<RawTransactionUnsafe>
    }

    private companion object {
        const val BATCH_START = 3_600_000L
        const val BATCH_END = 3_600_009L

        // A syntactically plain t-address placeholder; nothing here is decoded.
        const val T_ADDRESS = "t1-test-receiver"

        val EVERY_STEP =
            listOf(
                "fetchUtxos",
                "getBlockRange",
                "getSubtreeRoots IRONWOOD",
                "getSubtreeRoots ORCHARD",
                "getSubtreeRoots SAPLING",
                "getTAddressTransactions",
                "getTreeState",
                "observeMempool"
            )

        fun ServiceMode.label(): String = if (this == ServiceMode.Direct) "Direct" else javaClass.simpleName
    }
}
