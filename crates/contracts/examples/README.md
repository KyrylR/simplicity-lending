# Run the lending contracts on Liquid testnet

This Unix example exercises the contracts through the Rust SDK. It uses Blockstream's Liquid testnet Esplora endpoint and checks the genesis hash before starting. It does not start the web app or indexer.

## Build from the repository root

Use a current stable Rust toolchain. Build the contract artifacts with the same smplx revision as the workspace. The temporary installation keeps your existing Simplex CLI intact.

```sh
cli_root=$(mktemp -d)
cargo install --locked --root "$cli_root" --git https://github.com/KyrylR/smplx \
  --rev 0eb7775ea6804e31bc5196051f6dfec72e5b280f smplx-cli
(cd crates/contracts && "$cli_root/bin/simplex" build)
cargo test --locked -p lending-contracts --example liquid_e2e
cargo build --locked -p lending-contracts --example liquid_e2e
```

The test signs an entire cycle offline and checks that no outpoint is spent twice.

## Fund two consecutive cycles

Create a dedicated directory outside the repository. It holds two plaintext testnet recovery phrases and signed transactions. Keep the path for resuming or verifying the run. Keep its contents private and never supply existing wallet files.

```sh
state=$(mktemp -d "$HOME/liquid-lending.XXXXXXXX")
echo "$state"
runner=target/debug/examples/liquid_e2e
"$runner" "$state"
```

Send 100,000 testnet sats from the [Liquid testnet faucet](https://liquidtestnet.com/faucet) to the printed **borrower** address. Use an explicit L-BTC output. Wait for confirmation. Each cycle selects the largest available explicit borrower L-BTC output and requires at least 35,000 sats in that output.

```sh
"$runner" "$state" --preflight
```

Preflight signs and checks one fresh plan without broadcasting. The following command creates and broadcasts fresh plans, waiting for confirmation of each cycle before starting the next.

```sh
"$runner" "$state" --broadcast 2
```

Each cycle has 18 transactions. It creates a factory, issues a fee token and principal, funds the lender and exercises three separate offers.

- Cancel a pending offer and recover 6,600 sats of collateral.
- Accept and draw 10,000 units, repay 500 and then 10,500, release the collateral, and claim 10,900 lender units and 100 protocol units.
- Accept and draw a short loan, wait for maturity and liquidate 6,600 sats to the lender.

The cycle also retires the factory. Testnet assets and remaining change stay in the dedicated wallets.

## Verify or resume

```sh
"$runner" "$state" --verify 2
```

Expect 36 `confirmed` lines. Verification checks confirmation and compares the serialized transaction including its witnesses with the saved plan through the same Esplora service. It never broadcasts.

The count is the total number of cycles for that directory. If interrupted, rerun the same broadcast command with the same directory. The runner reuses saved plans and skips matching transactions found on the network. Run only one process per directory. A long interruption can leave a loan past its repayment deadline. Inspect the recorded transaction IDs before attempting recovery.
