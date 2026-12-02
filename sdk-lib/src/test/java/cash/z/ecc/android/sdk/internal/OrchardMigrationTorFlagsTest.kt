package cash.z.ecc.android.sdk.internal

import cash.z.ecc.android.sdk.model.SdkFlags
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertNotNull

/**
 * ZC-3210 (Fable review of f540e6a9): the Orchard migration's broadcast and observed-tip calls built their SDK
 * flags as `useTor && torClient != null`, so when the migration's own Tor client could not be made, a call the user
 * asked to send over Tor went directly. With Tor asked for, the flags must say Tor whether or not the client exists:
 * without a client the call then fails as a Tor failure.
 *
 * The flags come from one function of OrchardMigrationSdkImpl.kt (`migrationSdkFlags(useTor, torClientAvailable)`),
 * looked up by name so that this test compiles before it exists.
 */
class OrchardMigrationTorFlagsTest {
    private fun flags(
        useTor: Boolean,
        torClientAvailable: Boolean
    ): SdkFlags {
        val method =
            runCatching {
                Class
                    .forName("cash.z.ecc.android.sdk.internal.OrchardMigrationSdkImplKt")
                    .getDeclaredMethod(
                        "migrationSdkFlags",
                        Boolean::class.javaPrimitiveType,
                        Boolean::class.javaPrimitiveType
                    )
            }.getOrNull()
        assertNotNull(method, "OrchardMigrationSdkImpl.kt has no migrationSdkFlags(useTor, torClientAvailable)")
        method.isAccessible = true
        return method.invoke(null, useTor, torClientAvailable) as SdkFlags
    }

    @Test
    fun `with Tor asked for and no Tor client the migration still calls over Tor`() {
        assertEquals(true, flags(useTor = true, torClientAvailable = false).isTorEnabled)
    }

    @Test
    fun `with Tor asked for and a Tor client the migration calls over Tor`() {
        assertEquals(true, flags(useTor = true, torClientAvailable = true).isTorEnabled)
    }

    @Test
    fun `without Tor the migration calls directly`() {
        assertEquals(false, flags(useTor = false, torClientAvailable = false).isTorEnabled)
        assertEquals(false, flags(useTor = false, torClientAvailable = true).isExchangeRateEnabled)
    }
}
