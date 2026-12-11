package org.cashudevkit

import kotlinx.coroutines.async
import kotlinx.coroutines.awaitAll
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.runBlocking
import org.junit.jupiter.api.AfterEach
import org.junit.jupiter.api.Assertions.*
import org.junit.jupiter.api.BeforeEach
import org.junit.jupiter.api.Test
import java.io.File

class WalletTest {

    private lateinit var wallet: Wallet
    private lateinit var dbFile: File

    @BeforeEach
    fun setUp() {
        dbFile = File.createTempFile("cdk_test_", ".sqlite")
        val mnemonic = generateMnemonic()
        wallet = Wallet(
            mintUrl = "https://testnut.cashudevkit.org",
            unit = CurrencyUnit.Sat,
            mnemonic = mnemonic,
            store = WalletStore.Sqlite(path = dbFile.absolutePath),
            config = WalletConfig(targetProofCount = null),
        )
    }

    @AfterEach
    fun tearDown() {
        wallet.close()
        dbFile.delete()
    }

    @Test
    fun `initial balance is zero`() = runBlocking {
        val balance = wallet.totalBalance()
        assertEquals(0UL, balance.value)
    }

    @Test
    fun `in-memory sqlite handles concurrent access`() = runBlocking {
        val memoryWallet = Wallet(
            mintUrl = "https://testnut.cashudevkit.org",
            unit = CurrencyUnit.Sat,
            mnemonic = generateMnemonic(),
            store = WalletStore.Sqlite(path = ":memory:"),
            config = WalletConfig(targetProofCount = null),
        )

        try {
            val balances = coroutineScope {
                (0 until 64).map {
                    async { memoryWallet.totalBalance() }
                }.awaitAll()
            }

            balances.forEach { balance ->
                assertEquals(0UL, balance.value)
            }
        } finally {
            memoryWallet.close()
        }
    }

    private fun rateLimitedWallet(rateLimit: RateLimit?): Wallet = Wallet(
        mintUrl = "https://mint.example.com",
        unit = CurrencyUnit.Sat,
        mnemonic = generateMnemonic(),
        store = WalletStore.Sqlite(path = ":memory:"),
        config = WalletConfig(targetProofCount = null, rateLimit = rateLimit),
    )

    @Test
    fun `rate limit defaults to pacing`() {
        // Omitting the field is the backwards-compatible spelling and must keep
        // selecting the built-in default.
        val omitted = Wallet(
            mintUrl = "https://mint.example.com",
            unit = CurrencyUnit.Sat,
            mnemonic = generateMnemonic(),
            store = WalletStore.Sqlite(path = ":memory:"),
            config = WalletConfig(targetProofCount = null),
        )
        try {
            assertTrue(omitted.isRateLimited())
        } finally {
            omitted.close()
        }

        val explicit = rateLimitedWallet(RateLimit.Default)
        try {
            assertTrue(explicit.isRateLimited())
        } finally {
            explicit.close()
        }
    }

    @Test
    fun `rate limit can be disabled and re-enabled`() {
        val disabled = rateLimitedWallet(RateLimit.Disabled)
        try {
            assertFalse(disabled.isRateLimited())
            disabled.setRateLimit(RateLimit.Default)
            assertTrue(disabled.isRateLimited())
        } finally {
            disabled.close()
        }
    }

    @Test
    fun `custom rate limit paces the wallet`() {
        val custom = rateLimitedWallet(RateLimit.Custom(capacity = 5U, refillPerMinute = 30U))
        try {
            assertTrue(custom.isRateLimited())
        } finally {
            custom.close()
        }
    }

    @Test
    fun `zero rate limit values are rejected`() {
        assertThrows(FfiException::class.java) {
            rateLimitedWallet(RateLimit.Custom(capacity = 0U, refillPerMinute = 30U))
        }
        assertThrows(FfiException::class.java) {
            rateLimitedWallet(RateLimit.Custom(capacity = 5U, refillPerMinute = 0U))
        }
    }

    @Test
    fun `typed errors expose structured fields`(): Unit = runBlocking {
        val db = WalletSqliteDatabase.newInMemory()
        val mintUrl = MintUrl(url = "https://mint.example.com")
        val keysetId = "00357f5c7c28549f"
        val pubkey = "02a1633cafcc01ebfb6d78e39f687a1f0995c62fc95f51ead10a02ee0be551b5dc"

        db.addMint(mintUrl = mintUrl, mintInfo = null)
        db.addMintKeysets(
            mintUrl = mintUrl,
            keysets = listOf(
                KeySetInfo(
                    id = keysetId,
                    unit = CurrencyUnit.Sat,
                    active = true,
                    inputFeePpk = 0UL,
                    finalExpiry = null,
                )
            ),
        )
        db.addKeys(
            keyset = KeySet(
                id = keysetId,
                unit = CurrencyUnit.Sat,
                active = true,
                inputFeePpk = 0UL,
                keys = mapOf(1UL to pubkey),
                finalExpiry = null,
            )
        )

        val offlineWallet = Wallet(
            mintUrl = mintUrl.url,
            unit = CurrencyUnit.Sat,
            mnemonic = generateMnemonic(),
            store = WalletStore.Custom(db = db),
            config = WalletConfig(targetProofCount = null),
        )

        try {
            val sendOptions = SendOptions(
                memo = null,
                conditions = null,
                amountSplitTarget = SplitTarget.None,
                sendKind = SendKind.OnlineExact,
                includeFee = false,
                useP2bk = false,
                maxProofs = null,
                metadata = emptyMap(),
                p2pkSigningKeys = emptyList(),
                p2pkLockedProofSendMode = P2pkLockedProofSendMode.SWAP,
            )

            val insufficient = try {
                offlineWallet.prepareSend(amount = Amount(value = 100UL), options = sendOptions)
                fail<FfiException.InsufficientFunds>("Expected FfiException.InsufficientFunds")
            } catch (e: FfiException.InsufficientFunds) {
                e
            }
            assertEquals(0UL, insufficient.available)
            assertEquals(100UL, insufficient.needed)
            assertTrue(insufficient.errorMessage.isNotEmpty())

            val invalidToken = assertThrows(FfiException.InvalidToken::class.java) {
                Token.decode("not-a-valid-token")
            }
            assertTrue(invalidToken.errorMessage.isNotEmpty())

            val parseError = assertThrows(FfiException.Parse::class.java) {
                mnemonicToEntropy("not a valid mnemonic")
            }
            assertEquals("mnemonic", parseError.target)
            assertTrue(parseError.errorMessage.isNotEmpty())
        } finally {
            offlineWallet.close()
        }
    }

    @Test
    fun `mint flow`() = runBlocking {
        val quote = wallet.mintQuote(
            paymentMethod = PaymentMethod.Bolt11,
            amount = Amount(value = 100UL),
            description = null,
            extra = null,
        )

        assertTrue(quote.id.isNotEmpty())
        assertTrue(quote.request.isNotEmpty())

        // testnut pays quotes automatically, wait for payment to settle
        kotlinx.coroutines.delay(3000)

        val proofs = wallet.mint(
            quoteId = quote.id,
            amountSplitTarget = SplitTarget.None,
            spendingConditions = null,
        )

        assertTrue(proofs.isNotEmpty())

        val balance = wallet.totalBalance()
        assertEquals(100UL, balance.value)
    }
}
