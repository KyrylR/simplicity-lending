//! Explicit opt-in, Liquid testnet only. Never uses a pre-existing user wallet.
use anyhow::{Context, Result, ensure};
use simplex::{
    provider::{EsploraProvider, ProviderTrait, SimplicityNetwork},
    signer::Signer,
    utils::random_mnemonic,
};
use std::{
    fs,
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::PathBuf,
};

use lending_contracts::{
    programs::{
        asset_auth::AssetAuthWitnessParams,
        issuance_factory::{IssuanceFactory, IssuanceFactoryParameters},
        lending::{LendingOffer, LendingOfferParameters, OfferParameters},
        program::SimplexProgram,
    },
    utils::get_random_seed,
};
use simplex::{
    simplicityhl::elements::{AssetId, OutPoint, Script, Transaction, encode},
    transaction::{
        ChangeOutput, FinalTransaction as Ft, NativeSignature, PartialInput, PartialOutput, UTXO,
        partial_input::IssuanceInput,
    },
};
use std::{thread::sleep, time::Duration};

const API: &str = "https://blockstream.info/liquidtestnet/api";
const NET: SimplicityNetwork = SimplicityNetwork::LiquidTestnet;

fn provider() -> EsploraProvider {
    EsploraProvider::new(API.into(), NET)
}

struct Run {
    dir: PathBuf,
    api: EsploraProvider,
    borrower: Signer,
    lender: Signer,
}
impl Run {
    fn open(dir: PathBuf) -> Result<Self> {
        if !dir.exists() {
            fs::create_dir(&dir)?;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        }
        ensure!(
            dir.is_dir() && !dir.is_symlink() && dir.metadata()?.permissions().mode() & 0o077 == 0,
            "use a dedicated private directory"
        );
        let signer = |name: &str| -> Result<Signer> {
            let path = dir.join(name);
            if !path.exists() {
                let mut file = fs::OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .mode(0o600)
                    .open(&path)?;
                file.write_all(random_mnemonic().as_bytes())?;
                file.sync_all()?;
            }
            Ok(Signer::new(
                &fs::read_to_string(path)?,
                Box::new(provider()),
            ))
        };
        let borrower = signer("testnet-borrower")?;
        let lender = signer("testnet-lender")?;
        ensure!(borrower.get_address() != lender.get_address());
        let mut api = provider();
        api.confirmation_attempts = 60;
        ensure!(
            api.fetch_block_hash_at_height(0)? == NET.genesis_block_hash().to_string(),
            "unexpected genesis"
        );
        Ok(Self {
            dir,
            api,
            borrower,
            lender,
        })
    }
}
const NATIVE: Option<NativeSignature> = Some(NativeSignature::Ecdsa);
const COLLATERAL: u64 = 6600;
const PRINCIPAL: u64 = 10000;
const INTEREST: u64 = 1000;
const PARTIAL: u64 = 500;

fn coin(t: &Transaction, i: usize) -> UTXO {
    UTXO {
        outpoint: OutPoint::new(t.txid(), i as u32),
        txout: t.output[i].clone(),
        secrets: None,
    }
}
fn spend(ft: &mut Ft, u: UTXO) {
    ft.add_input(PartialInput::new(u), NATIVE);
}
fn pay(ft: &mut Ft, who: &Signer, n: u64, asset: AssetId) {
    ft.add_output(PartialOutput::new(
        who.get_address().script_pubkey(),
        n,
        asset,
    ));
}
fn check(u: &UTXO, script: Script, n: u64, asset: AssetId) -> Result<()> {
    ensure!(
        u.txout.script_pubkey == script && u.explicit_asset() == asset && u.explicit_amount() == n,
        "unexpected output {}",
        u.outpoint
    );
    Ok(())
}

struct Plan(Vec<(String, Transaction)>);
impl Plan {
    // Explicit change is carried between transactions. No wallet coin selection or shared factory lookup.
    fn sign(
        &mut self,
        label: &str,
        signer: &Signer,
        mut ft: Ft,
        funding: &mut UTXO,
    ) -> Result<Transaction> {
        if !ft
            .inputs()
            .iter()
            .any(|input| input.partial_input.outpoint == funding.outpoint)
        {
            spend(&mut ft, funding.clone());
        }
        ft.add_change(ChangeOutput::new(signer.get_address().script_pubkey()));
        // The SDK appends change and then the network fee.
        let change = ft.n_outputs();
        let (tx, fee) = signer
            .finalize_strict(&ft, 200.0)
            .with_context(|| format!("signing {label}"))?;
        ensure!(
            tx.output.len() == change + 2 && fee > 0 && fee < 4000,
            "unexpected change or fee for {label}"
        );
        *funding = coin(&tx, change);
        check(
            funding,
            signer.get_address().script_pubkey(),
            funding.explicit_amount(),
            NET.policy_asset(),
        )?;
        println!("planned {label} {} fee={fee}", tx.txid());
        self.0.push((label.into(), tx.clone()));
        Ok(tx)
    }
    fn issue(&mut self, label: &str, who: &Signer, funding: &mut UTXO, n: u64) -> Result<UTXO> {
        let mut ft = Ft::new();
        let asset = ft
            .add_issuance_input(
                PartialInput::new(funding.clone()),
                IssuanceInput::new_issuance(n, 0, get_random_seed()),
                NATIVE,
            )
            .asset_id;
        pay(&mut ft, who, n, asset);
        Ok(coin(&self.sign(label, who, ft, funding)?, 0))
    }
}
impl Run {
    fn plan(&self, funding: &mut UTXO, height: u32) -> Result<Plan> {
        let mut plan = Plan(Vec::new());
        let b = &self.borrower;
        let l = &self.lender;
        let btc = NET.policy_asset();
        let factory = IssuanceFactory::new(IssuanceFactoryParameters {
            issuing_utxos_count: 2,
            reissuance_flags: 0,
            network: NET,
        });
        let mut ft = Ft::new();
        let token = ft
            .add_issuance_input(
                PartialInput::new(funding.clone()),
                IssuanceInput::new_issuance(2, 0, get_random_seed()),
                NATIVE,
            )
            .asset_id;
        pay(&mut ft, b, 1, token);
        factory.attach_creation(&mut ft, token, 1);
        let mut factory_tx = plan.sign("factory", b, ft, funding)?;
        ensure!(IssuanceFactory::try_from_tx(&factory_tx, NET)?.1 == token);
        let keeper = plan.issue("keeper", b, funding, 1)?;
        let principal = plan.issue("principal", b, funding, 2 * PRINCIPAL + INTEREST)?;
        let asset = principal.explicit_asset();
        let mut ft = Ft::new();
        spend(&mut ft, principal);
        pay(&mut ft, l, PRINCIPAL, asset);
        pay(&mut ft, l, PRINCIPAL, asset);
        pay(&mut ft, b, INTEREST, asset);
        pay(&mut ft, l, 10000, btc);
        let funds = plan.sign("fund-lender", b, ft, funding)?;
        let mut lender_funding = coin(&funds, 3);
        // Start the short loan first so it can mature while the other two offers settle.
        let mut default_loan = None;
        for kind in ["default", "cancel", "repay"] {
            let mut ft = Ft::new();
            let entropy = get_random_seed();
            let auth = coin(&factory_tx, 0);
            let factory_coin = coin(&factory_tx, 1);
            check(&auth, b.get_address().script_pubkey(), 1, token)?;
            check(&factory_coin, factory.get_script_pubkey(), 1, token)?;
            spend(&mut ft, auth);
            pay(&mut ft, b, 1, token);
            let borrower_nft = factory
                .attach_assets_issuance(
                    &mut ft,
                    factory_coin,
                    IssuanceInput::new_issuance(1, 0, entropy),
                )
                .asset_id;
            let lender_nft = ft
                .add_issuance_input(
                    PartialInput::new(funding.clone()),
                    IssuanceInput::new_issuance(1, 0, entropy),
                    NATIVE,
                )
                .asset_id;
            pay(&mut ft, b, 1, borrower_nft);
            let terms = OfferParameters {
                principal_amount: PRINCIPAL,
                collateral_amount: COLLATERAL,
                principal_interest_rate: 1000,
                loan_expiration_time: height + if kind == "default" { 2 } else { 120 },
            };
            let p = LendingOfferParameters {
                offer_parameters: terms,
                network: NET,
                collateral_asset_id: btc,
                principal_asset_id: asset,
                borrower_nft_asset_id: borrower_nft,
                lender_nft_asset_id: lender_nft,
                protocol_fee_keeper_asset_id: keeper.explicit_asset(),
            };
            let mut offer = LendingOffer::new_pending(p);
            offer.attach_creation(&mut ft);
            let stage = |name: &str| format!("{kind}-{name}");
            factory_tx = plan.sign(&stage("offer"), b, ft, funding)?;
            let loan = coin(&factory_tx, 5);
            check(&loan, offer.get_script_pubkey(), COLLATERAL, btc)?;
            ensure!(
                LendingOffer::try_from_tx(&factory_tx, keeper.explicit_asset(), NET)?
                    .get_script_pubkey()
                    == loan.txout.script_pubkey
            );
            let borrower_coin = coin(&factory_tx, 2);
            let nft_lock = coin(&factory_tx, 3);
            let mut ft = Ft::new();
            if kind == "cancel" {
                offer.attach_cancellation(&mut ft, loan, nft_lock);
                spend(&mut ft, borrower_coin);
                pay(&mut ft, b, COLLATERAL, btc);
                let cancel = plan.sign("cancel-return", b, ft, funding)?;
                check(
                    &coin(&cancel, 2),
                    b.get_address().script_pubkey(),
                    COLLATERAL,
                    btc,
                )?;
                continue;
            }
            offer.attach_acceptance(&mut ft, loan, nft_lock);
            spend(&mut ft, coin(&funds, usize::from(kind == "repay")));
            pay(&mut ft, l, 1, lender_nft);
            let active = plan.sign(&stage("accept"), l, ft, &mut lender_funding)?;
            ensure!(offer.is_active_offer() && offer.get_current_debt() == PRINCIPAL + INTEREST);
            check(
                &coin(&active, 0),
                offer.get_script_pubkey(),
                COLLATERAL,
                btc,
            )?;
            let mut ft = Ft::new();
            spend(&mut ft, borrower_coin);
            pay(&mut ft, b, 1, borrower_nft);
            p.get_principal_output_asset_auth().attach_unlocking(
                &mut ft,
                coin(&active, 1),
                AssetAuthWitnessParams::new(0, 0),
            );
            pay(&mut ft, b, PRINCIPAL, asset);
            let claim = plan.sign(&stage("draw"), b, ft, funding)?;
            check(
                &coin(&claim, 1),
                b.get_address().script_pubkey(),
                PRINCIPAL,
                asset,
            )?;
            if kind == "default" {
                default_loan = Some((offer, active));
                continue;
            }

            let mut ft = Ft::new();
            spend(&mut ft, coin(&claim, 0));
            pay(&mut ft, b, 1, borrower_nft);
            offer.attach_partial_repayment(&mut ft, coin(&active, 0), None, None, PARTIAL);
            spend(&mut ft, coin(&claim, 1));
            let released = COLLATERAL * PARTIAL / (PRINCIPAL + INTEREST);
            pay(&mut ft, b, released, btc);
            pay(&mut ft, b, PRINCIPAL - PARTIAL, asset);
            let part = plan.sign("partial", b, ft, funding)?;
            ensure!(offer.get_current_debt() == PRINCIPAL + INTEREST - PARTIAL);
            check(
                &coin(&part, 1),
                offer.get_script_pubkey(),
                COLLATERAL - released,
                btc,
            )?;
            check(
                &coin(&part, 4),
                b.get_address().script_pubkey(),
                released,
                btc,
            )?;
            check(
                &coin(&part, 2),
                p.get_active_lender_vault().get_script_pubkey(),
                450,
                asset,
            )?;
            check(
                &coin(&part, 3),
                p.get_active_protocol_fee_vault().get_script_pubkey(),
                50,
                asset,
            )?;

            let mut ft = Ft::new();
            spend(&mut ft, coin(&part, 0));
            offer.attach_full_repayment(
                &mut ft,
                coin(&part, 1),
                Some(coin(&part, 2)),
                Some(coin(&part, 3)),
            );
            spend(&mut ft, coin(&part, 5));
            spend(&mut ft, coin(&funds, 2));
            pay(&mut ft, b, COLLATERAL - released, btc);
            let paid = plan.sign("final", b, ft, funding)?;
            ensure!(offer.get_current_debt() == 0);
            check(
                &coin(&paid, 3),
                b.get_address().script_pubkey(),
                COLLATERAL - released,
                btc,
            )?;
            let protocol = terms.get_total_protocol_fee();
            for (label, vault, index, owner, auth, amount, fee_coin, burn) in [
                (
                    "lender-claim",
                    p.get_finalized_lender_vault(),
                    1,
                    l,
                    coin(&active, 2),
                    PRINCIPAL + INTEREST - protocol,
                    &mut lender_funding,
                    true,
                ),
                (
                    "fee-claim",
                    p.get_finalized_protocol_fee_vault(),
                    2,
                    b,
                    keeper.clone(),
                    protocol,
                    &mut *funding,
                    false,
                ),
            ] {
                check(
                    &coin(&paid, index),
                    vault.get_script_pubkey(),
                    amount,
                    asset,
                )?;
                let mut ft = Ft::new();
                let id = auth.explicit_asset();
                spend(&mut ft, auth);
                let dest = if burn {
                    Script::new_op_return(b"burn")
                } else {
                    owner.get_address().script_pubkey()
                };
                ft.add_output(PartialOutput::new(dest, 1, id));
                vault.attach_withdrawing_all(&mut ft, coin(&paid, index), 0, 0);
                pay(&mut ft, owner, amount, asset);
                let withdraw = plan.sign(label, owner, ft, fee_coin)?;
                check(
                    &coin(&withdraw, 1),
                    owner.get_address().script_pubkey(),
                    amount,
                    asset,
                )?;
            }
        }
        // The factory requires its own input first, followed by the authorization token.
        let mut ft = Ft::new();
        factory.attach_factory_removing(&mut ft, coin(&factory_tx, 1));
        spend(&mut ft, coin(&factory_tx, 0));
        plan.sign("retire", b, ft, funding)?;

        let (default, active) = default_loan.context("missing active loan for liquidation")?;
        let mut ft = Ft::new();
        default.attach_liquidation(&mut ft, coin(&active, 0));
        spend(&mut ft, coin(&active, 2));
        pay(&mut ft, l, COLLATERAL, btc);
        let liquidation = plan.sign("liquidate", l, ft, &mut lender_funding)?;
        check(
            &coin(&liquidation, 1),
            l.get_address().script_pubkey(),
            COLLATERAL,
            btc,
        )?;
        Ok(plan)
    }
}

impl Run {
    fn prepare(&self) -> Result<Plan> {
        let height = self.api.fetch_tip_height()?;
        let mut funding = self
            .borrower
            .get_utxos_asset(NET.policy_asset())?
            .into_iter()
            .filter(|u| u.is_explicit())
            .max_by_key(|u| u.explicit_amount())
            .context("fund the dedicated Liquid testnet address first")?;
        ensure!(
            funding.explicit_amount() >= 35000,
            "need 35000 testnet sats"
        );
        println!(
            "start height={height} funding={} sats={}",
            funding.outpoint,
            funding.explicit_amount()
        );
        let plan = self.plan(&mut funding, height)?;
        println!(
            "preflight {} tx, {} sats in final borrower change",
            plan.0.len(),
            funding.explicit_amount()
        );
        Ok(plan)
    }

    fn cycle(&self, n: u32, broadcast: bool) -> Result<()> {
        let file = self.dir.join(format!("cycle-{n}.tsv"));
        let resuming = file.exists();
        if !resuming {
            ensure!(broadcast, "cycle {n} has no saved plan");
            let plan = self.prepare()?;
            let tmp = file.with_extension("tmp");
            let mut out = fs::File::create(&tmp)?;
            for (name, tx) in plan.0 {
                writeln!(out, "{name}\t{}\t{}", tx.txid(), encode::serialize_hex(&tx))?;
            }
            out.sync_all()?;
            fs::rename(tmp, &file)?;
        }
        let mut txs = Vec::new();
        for line in fs::read_to_string(file)?.lines() {
            let [name, id, bytes]: [&str; 3] = line
                .split('\t')
                .collect::<Vec<_>>()
                .try_into()
                .map_err(|_| anyhow::anyhow!("invalid plan"))?;
            let tx: Transaction = encode::deserialize(&hex::decode(bytes)?)?;
            ensure!(tx.txid().to_string() == id);
            txs.push((name.to_owned(), tx));
        }
        ensure!(txs.len() == 18);
        if broadcast {
            for (name, tx) in &txs {
                let id = tx.txid();
                if resuming && let Ok(found) = self.api.fetch_transaction(&id) {
                    ensure!(found == *tx);
                    println!("known {n} {name} {id}");
                    continue;
                }
                if name == "liquidate" {
                    let expiry = tx.lock_time.to_consensus_u32();
                    println!("waiting for maturity at {expiry}");
                    while self.api.fetch_tip_height()? < expiry {
                        sleep(Duration::from_secs(10));
                    }
                }
                let receipt = self
                    .api
                    .broadcast_transaction(tx)
                    .with_context(|| format!("broadcast {name} {id}"))?;
                ensure!(receipt.txid() == id);
                println!("sent {n} {name} {id}");
            }
        }
        for (name, tx) in &txs {
            let id = tx.txid();
            self.api.wait(&id)?;
            ensure!(
                encode::serialize(&self.api.fetch_transaction(&id)?) == encode::serialize(tx),
                "on-chain bytes differ for {id}"
            );
            println!("confirmed {n} {name} {id}");
        }
        Ok(())
    }
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let run = Run::open(
        args.next()
            .context("expected a dedicated testnet state directory")?
            .into(),
    )?;
    println!("borrower {}", run.borrower.get_address());
    println!("lender {}", run.lender.get_address());
    match args.next().as_deref() {
        None => (),
        Some("--preflight") => {
            run.prepare()?;
        }
        Some(mode @ ("--broadcast" | "--verify")) => {
            let total: u32 = args.next().context("expected total cycle count")?.parse()?;
            ensure!(total > 0 && args.next().is_none());
            for n in 1..=total {
                run.cycle(n, mode == "--broadcast")?;
            }
        }
        _ => anyhow::bail!("expected --preflight, --verify COUNT or --broadcast COUNT"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sign_complete_cycle_offline() -> Result<()> {
        let participant = || Signer::from_mnemonic(&random_mnemonic(), NET);
        let run = Run {
            dir: PathBuf::new(),
            api: provider(),
            borrower: participant(),
            lender: participant(),
        };
        let mut funding = UTXO::explicit(
            OutPoint::new(
                simplex::simplicityhl::elements::Txid::from_byte_array([1; 32]),
                0,
            ),
            run.borrower.get_address().script_pubkey(),
            100000,
            NET.policy_asset(),
        );
        let mut available = std::collections::HashSet::from([funding.outpoint]);
        let plan = run.plan(&mut funding, 2745700)?;
        ensure!(plan.0.len() == 18);
        for (name, tx) in plan.0 {
            for i in &tx.input {
                ensure!(
                    available.remove(&i.previous_output),
                    "{name} spends a missing or previously spent output"
                );
            }
            for i in 0..tx.output.len() {
                available.insert(OutPoint::new(tx.txid(), i as u32));
            }
        }
        ensure!(available.contains(&funding.outpoint));
        Ok(())
    }
}
