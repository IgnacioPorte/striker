//! Integer bid-side math for a single fixture lot. No live reads or ask-side pricing.

use crate::Result;

const U63_MAX: u128 = i64::MAX as u128;
const BPS: u128 = 10_000;
const WEI_PER_ETH: u128 = 1_000_000_000_000_000_000;
// Paper valuation from the preview: 100 Demo USD base units per USDC base unit.
const DEMO_RAW_PER_USDC_RAW: u128 = 100;

pub struct BidInput {
    /// Sats received on Arkade, equal to cbBTC base units sold on fake Base (eight decimals).
    pub quantity_sats: u64,
    /// Exact-input fixture proceeds in USDC base units (six decimals), already net of pool fee
    /// and price impact. Do not subtract a second pool fee.
    pub proceeds_usdc_raw: u64,
    pub gas_usdc_raw: u64,
    pub slippage_bps: u16,
    pub margin_bps: u16,
}

pub struct Bid {
    pub(crate) quantity_sats: u64,
    pub(crate) max_payout_demo_raw: u64,
    pub(crate) min_output_usdc_raw: u64,
}

fn raw(value: u128, positive: bool, name: &str) -> Result<u64> {
    if value > U63_MAX || (positive && value == 0) {
        return Err(format!(
            "{name} outside {}u63",
            if positive { "positive " } else { "" }
        )
        .into());
    }
    Ok(u64::try_from(value)?)
}

/// Value the total fixture fee budget at the conservative ceiling, rounding up to raw USDC.
/// The caller supplies static fixture values, not a timestamped price feed.
pub fn value_gas(
    gas_wei: u64,
    mark_usdc_raw_per_eth: u64,
    ceiling_usdc_raw_per_eth: u64,
) -> Result<u64> {
    let gas = u128::from(raw(gas_wei.into(), false, "gas wei")?);
    raw(mark_usdc_raw_per_eth.into(), true, "gas valuation mark")?;
    let ceiling = u128::from(raw(
        ceiling_usdc_raw_per_eth.into(),
        true,
        "gas valuation ceiling",
    )?);
    if ceiling < u128::from(mark_usdc_raw_per_eth) {
        return Err("gas valuation ceiling below mark".into());
    }
    raw((gas * ceiling).div_ceil(WEI_PER_ETH), false, "valued gas")
}

fn sell_min_output(proceeds_usdc_raw: u64, slippage_bps: u16) -> Result<u64> {
    let proceeds = u128::from(raw(proceeds_usdc_raw.into(), true, "USDC proceeds")?);
    let slippage = u128::from(slippage_bps);
    if slippage >= BPS {
        return Err("slippage bps out of range".into());
    }
    raw(
        proceeds * (BPS - slippage) / BPS,
        true,
        "hedge minimum output",
    )
}

impl BidInput {
    pub fn price(self) -> Result<Bid> {
        let min_output = sell_min_output(self.proceeds_usdc_raw, self.slippage_bps)?;
        let margin_bps = u128::from(self.margin_bps);
        if margin_bps >= BPS {
            return Err("margin bps out of range".into());
        }
        let margin = (u128::from(self.proceeds_usdc_raw) * margin_bps).div_ceil(BPS);
        Bid::from_costs(self.quantity_sats, min_output, self.gas_usdc_raw, margin)
    }
}

impl Bid {
    fn from_costs(
        quantity_sats: u64,
        min_output_usdc_raw: u64,
        gas_usdc_raw: u64,
        margin_usdc_raw: u128,
    ) -> Result<Self> {
        raw(quantity_sats.into(), true, "quantity sats")?;
        raw(gas_usdc_raw.into(), false, "gas USDC")?;
        let payout = u128::from(min_output_usdc_raw)
            .checked_sub(u128::from(gas_usdc_raw) + margin_usdc_raw)
            .filter(|&p| p > 0)
            .ok_or("nonpositive bid payout after costs")?;
        Ok(Self {
            quantity_sats,
            max_payout_demo_raw: raw(payout * DEMO_RAW_PER_USDC_RAW, true, "bid payout")?,
            min_output_usdc_raw,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buying_maker_btc_pays_at_most_the_exact_input_proceeds_less_costs() -> Result<()> {
        // The preview's bid vector uses an absolute 10,000 raw USDC adverse allowance.
        let bid = Bid::from_costs(10_000, 9_994_000 - 10_000, 2_000, 20_000)?;
        assert_eq!(bid.quantity_sats, 10_000);
        assert_eq!(bid.min_output_usdc_raw, 9_984_000);
        assert_eq!(bid.max_payout_demo_raw, 996_200_000);
        Ok(())
    }

    #[test]
    fn rounds_protected_output_down_without_charging_pool_fee_again() -> Result<()> {
        assert_eq!(sell_min_output(10_001, 1)?, 9_999);
        assert_eq!(sell_min_output(10_001, 0)?, 10_001);
        assert!(sell_min_output(10_001, 10_000).is_err());
        assert!(sell_min_output(1, 1).is_err());
        Ok(())
    }

    #[test]
    fn fee_valuation_uses_the_ceiling_and_rounds_up() -> Result<()> {
        assert_eq!(value_gas(1, 3_000_000_000, 3_100_000_000)?, 1);
        assert_eq!(
            value_gas(1_000_000_000_000, 3_000_000_000, 3_100_000_000)?,
            3_100
        );
        assert!(value_gas(1, 3_000_000_000, 1).is_err());
        assert!(value_gas(u64::MAX, 1, 1).is_err());
        assert!(value_gas(i64::MAX as u64, 1, i64::MAX as u64).is_err());
        Ok(())
    }

    #[test]
    fn subtracts_rounded_up_margin_on_the_original_net_quote() -> Result<()> {
        let bid = BidInput {
            quantity_sats: 10_000,
            proceeds_usdc_raw: 10_001,
            gas_usdc_raw: 2_000,
            slippage_bps: 1,
            margin_bps: 1,
        }
        .price()?;
        assert_eq!(bid.min_output_usdc_raw, 9_999);
        assert_eq!(bid.max_payout_demo_raw, 799_700);
        Ok(())
    }

    #[test]
    fn refuses_nonpositive_payout_and_unsafe_bounds() {
        let input = || BidInput {
            quantity_sats: 10_000,
            proceeds_usdc_raw: 30_000,
            gas_usdc_raw: 10_000,
            slippage_bps: 0,
            margin_bps: 0,
        };
        assert!(Bid::from_costs(10_000, 30_000 - 10_000, 10_000, 10_000).is_err());
        assert!(Bid::from_costs(10_000, 30_000 - 10_000, 10_000, 10_001).is_err());
        for invalid in [
            BidInput {
                quantity_sats: 0,
                ..input()
            },
            BidInput {
                quantity_sats: u64::MAX,
                ..input()
            },
            BidInput {
                proceeds_usdc_raw: 0,
                ..input()
            },
            BidInput {
                proceeds_usdc_raw: u64::MAX,
                ..input()
            },
            BidInput {
                proceeds_usdc_raw: i64::MAX as u64,
                ..input()
            },
            BidInput {
                gas_usdc_raw: u64::MAX,
                ..input()
            },
            BidInput {
                margin_bps: 10_000,
                ..input()
            },
        ] {
            assert!(invalid.price().is_err());
        }
    }
}
