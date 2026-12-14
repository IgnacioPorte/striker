// Taker B: our own taker, a plain Ark wallet trading through the Striker API with the TypeScript
// taker SDK (sdk/ts). Fresh key per taker, funded from the faucet.
import { StrikerClient, type TakerCoin, trade, type TradeParams } from '../../sdk/ts/src/index.js';
import { coinsAt, type Env, faucet, freshSecret, harnessWallet, waitFor } from '../env.js';

export async function takerB(env: Env, sats: bigint) {
  const secret = freshSecret();
  const w = await harnessWallet(env, secret);
  faucet(w.address, sats);
  await waitFor(async () => (await coinsAt(env, w.address)).length > 0 || undefined, 'taker B funding');
  const script = w.wallet.offchainTapscript;

  /** The wallet's spendable coins, as the SDK takes them. */
  const coins = async (): Promise<TakerCoin[]> =>
    (await coinsAt(env, w.address)).map(coin => ({ coin, tapTree: script.encode(), leaf: script.forfeit() }));

  return {
    ...w,
    secret,
    coins,
    /** Trades once through the API; payout and change go to the wallet's own address. */
    async trade(
      api: string,
      p: Omit<TradeParams, 'api' | 'checkpointTapscript' | 'secret' | 'coins' | 'payout' | 'change'>,
    ) {
      return trade({
        ...p,
        api,
        checkpointTapscript: env.info.checkpointTapscript,
        secret,
        coins: await coins(),
        payout: w.address,
        change: w.address,
      });
    },
    client: (api: string) => new StrikerClient(api),
  };
}
export type TakerB = Awaited<ReturnType<typeof takerB>>;
