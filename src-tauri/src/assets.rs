//! 持仓估值：资产面板、CLI 的 `assets.show`、菜单栏盈亏共用这一份口径。
//!
//! 以前 `lib.rs` 的 `ledger_assets` 和 `cli.rs` 的 `assets.show` 各写了一遍，
//! 字段和兜底规则都不一样：CLI 少了按账户拆分和现金，GUI 拿不到行情就把整行
//! 跳过去。同一只票在自选里有价、在账号页里整行消失，就是这么来的。
//!
//! 这里的规矩只有两条：
//!
//! 1. **持仓存在就必须上榜**。拿不到行情就拿成本价顶着，`priced` 标成 `false`，
//!    让界面自己去提示「这条没取到报价」，而不是把用户填过的仓位藏起来。
//! 2. **只算一次**。金额统一在最后的显示币种上取整到分，中途都用 `f64`，
//!    避免逐行取整之后合计对不上。

use serde::Serialize;

use crate::model::{merge_positions, AppData, Snapshot, Stock};

/// 一行持仓。金额都是显示币种的「分」，跟账本自己的钱单位对齐。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AssetLine {
    pub id: String,
    pub name: String,
    pub market: String,
    pub shares: f64,
    /// 有行情就是最新价；没行情退化成成本价，配合 `priced: false` 一起看
    pub price: f64,
    /// 这一行的 `price` 是不是实时行情
    pub priced: bool,
    pub value: i64,
    pub cost: i64,
    pub pnl: i64,
}

/// 一个券商账户的汇总。`holdings` 是真正持有的只数，`unpriced` 是其中没取到
/// 行情的只数——两者不等时界面要说明白，别让人以为仓位丢了。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AssetAccount {
    pub id: String,
    pub name: String,
    pub holdings: usize,
    pub unpriced: usize,
    pub value: i64,
    pub cash: i64,
    pub total: i64,
    pub cost: i64,
    pub pnl: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AssetView {
    pub currency: String,
    pub lines: Vec<AssetLine>,
    pub accounts: Vec<AssetAccount>,
    pub market_value: i64,
    pub cash: i64,
    pub total: i64,
    pub cost: i64,
    pub pnl: i64,
    /// 全部持仓里没取到行情的只数，0 表示这份估值是完整的
    pub unpriced: usize,
    /// 行情快照的时间戳，0 表示这份数据压根没刷过
    pub priced_at: i64,
}

fn cents(value: f64) -> i64 {
    if !value.is_finite() {
        return 0;
    }
    (value * 100.0).round() as i64
}

/// 自选列表 + 各账户持仓的并集。
///
/// 用户可能先把票从自选里删了、账户里的仓位还在（手机端删自选不删持仓）。
/// 只遍历 `data.stocks` 的话，这些仓位会凭空消失，账号页的市值就少一块。
fn holding_ids(data: &AppData) -> Vec<String> {
    let mut ids: Vec<String> = data.stocks.iter().map(|s| s.id.clone()).collect();
    for account in data.accounts.iter() {
        for id in account.entries.keys() {
            if !ids.iter().any(|known| known == id) {
                ids.push(id.clone());
            }
        }
    }
    ids
}

/// 估值要用到的全部标的，自选里没有的按 id 反推出来。
///
/// CLI 拿它去拉一次行情，GUI 走 `refresh`；两边取的是同一批 id，不会出现
/// 「面板里有价、账号页里没价」。
pub fn quote_targets(data: &AppData) -> Vec<Stock> {
    holding_ids(data)
        .iter()
        .map(|id| {
            data.stocks
                .iter()
                .find(|s| &s.id == id)
                .cloned()
                .unwrap_or_else(|| crate::synthetic_stock(id))
        })
        .collect()
}

/// 拿到这只票的元数据：优先用自选里的那条，自选里没有就按 id 反推。
fn stock_for<'a>(data: &'a AppData, synthesized: &'a mut Vec<Stock>, id: &str) -> &'a Stock {
    if let Some(stock) = data.stocks.iter().find(|s| s.id == id) {
        return stock;
    }
    synthesized.push(crate::synthetic_stock(id));
    synthesized.last().expect("刚放进去的")
}

pub fn compute(data: &AppData, snap: &Snapshot) -> AssetView {
    let currency = data.settings.currency.clone();
    let ids = holding_ids(data);
    let mut synthesized: Vec<Stock> = Vec::new();

    let mut lines: Vec<AssetLine> = Vec::new();
    let mut market_value = 0.0f64;
    let mut cost = 0.0f64;

    for id in ids.iter() {
        let Some(merged) = merge_positions(&data.accounts, id) else {
            continue;
        };
        let stock = stock_for(data, &mut synthesized, id);
        let quote = snap.quotes.get(id).filter(|q| q.price > 0.0);
        let priced = quote.is_some();
        // 没行情就拿成本价顶上：市值等于成本，盈亏记 0，用户看到的是「仓位还在，
        // 只是没报价」，而不是一行空白。
        let price = quote.map(|q| q.price).unwrap_or(merged.cost_price);

        let value = snap.rates.convert(merged.value(price), stock.market, &currency);
        let basis = snap.rates.convert(merged.basis(), stock.market, &currency);
        market_value += value;
        cost += basis;

        let name = if stock.name.is_empty() {
            quote.map(|q| q.name.clone()).unwrap_or_default()
        } else {
            stock.name.clone()
        };
        lines.push(AssetLine {
            id: stock.id.clone(),
            name: if name.is_empty() {
                stock.code.clone()
            } else {
                name
            },
            market: stock.market.key().to_string(),
            shares: merged.shares,
            price,
            priced,
            value: cents(value),
            cost: cents(basis),
            pnl: cents(value - basis),
        });
    }

    let mut accounts: Vec<AssetAccount> = Vec::new();
    let mut total_cash = 0.0f64;
    for account in data.accounts.iter() {
        let mut value = 0.0f64;
        let mut basis = 0.0f64;
        let mut holdings = 0usize;
        let mut unpriced = 0usize;
        for (stock_id, position) in account.entries.iter() {
            if position.shares <= 0.0 || position.cost_price < 0.0 {
                continue;
            }
            let stock = stock_for(data, &mut synthesized, stock_id);
            let quote = snap.quotes.get(stock_id).filter(|q| q.price > 0.0);
            let price = quote.map(|q| q.price).unwrap_or(position.cost_price);
            if quote.is_none() {
                unpriced += 1;
            }
            value += snap
                .rates
                .convert(position.shares * price, stock.market, &currency);
            basis += snap
                .rates
                .convert(position.shares * position.cost_price, stock.market, &currency);
            holdings += 1;
        }
        // 现金不参与盈亏（它本来就没涨跌），但算总值时要加进来
        total_cash += account.cash;
        accounts.push(AssetAccount {
            id: account.id.clone(),
            name: account.name.clone(),
            holdings,
            unpriced,
            value: cents(value),
            cash: cents(account.cash),
            total: cents(value + account.cash),
            cost: cents(basis),
            pnl: cents(value - basis),
        });
    }

    AssetView {
        currency,
        unpriced: lines.iter().filter(|line| !line.priced).count(),
        priced_at: snap.updated_at,
        lines,
        accounts,
        market_value: cents(market_value),
        cash: cents(total_cash),
        total: cents(market_value + total_cash),
        cost: cents(cost),
        pnl: cents(market_value - cost),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Account, Market, Position, Quote};

    fn stock(id: &str, market: Market) -> Stock {
        Stock {
            id: id.into(),
            code: id.trim_start_matches(|c: char| c.is_ascii_alphabetic() || c == '_').to_string(),
            name: "测试".into(),
            market,
            alert: None,
            secid: None,
            legacy_cost_price: None,
            legacy_shares: None,
        }
    }

    fn quote(id: &str, price: f64) -> Quote {
        Quote {
            id: id.into(),
            name: "测试".into(),
            price,
            change: 0.0,
            change_percent: 0.0,
            prev_close: price,
            time: String::new(),
            currency: "CNY".into(),
            extended_price: None,
            extended_change_percent: None,
            extended_label: None,
        }
    }

    fn data_with(position: Option<Position>) -> AppData {
        let mut data = AppData::default();
        data.stocks.push(stock("sh600000", Market::A));
        let mut account = Account::new("主账户");
        if let Some(position) = position {
            account.entries.insert("sh600000".into(), position);
        }
        account.cash = 500.0;
        data.accounts = vec![account];
        data
    }

    #[test]
    fn missing_quote_falls_back_to_cost_instead_of_dropping_the_row() {
        let data = data_with(Some(Position {
            cost_price: 10.0,
            shares: 100.0,
        }));
        let view = compute(&data, &Snapshot::default());
        assert_eq!(view.lines.len(), 1, "没行情也必须留在榜上");
        let line = &view.lines[0];
        assert!(!line.priced);
        assert!((line.price - 10.0).abs() < 1e-9);
        assert_eq!(line.pnl, 0);
        assert_eq!(line.value, 100_000);
        assert_eq!(view.unpriced, 1);
        // 账户层面同理：持仓 1 只、没取到 1 只、现金照样算进总值
        assert_eq!(view.accounts[0].holdings, 1);
        assert_eq!(view.accounts[0].unpriced, 1);
        assert_eq!(view.total, 100_000 + 50_000);
    }

    #[test]
    fn priced_row_reports_pnl_against_cost() {
        let data = data_with(Some(Position {
            cost_price: 10.0,
            shares: 100.0,
        }));
        let mut snap = Snapshot::default();
        snap.quotes.insert("sh600000".into(), quote("sh600000", 12.0));
        let view = compute(&data, &snap);
        let line = &view.lines[0];
        assert!(line.priced);
        assert_eq!(line.value, 120_000);
        assert_eq!(line.cost, 100_000);
        assert_eq!(line.pnl, 20_000);
        assert_eq!(view.unpriced, 0);
    }

    #[test]
    fn position_without_a_watchlist_entry_still_counts() {
        // 从自选里删了票、账户里还留着仓位：不能因为查不到元数据就吞掉
        let mut data = AppData::default();
        let mut account = Account::new("主账户");
        account.entries.insert(
            "hk00700".into(),
            Position {
                cost_price: 400.0,
                shares: 10.0,
            },
        );
        data.accounts = vec![account];
        let mut snap = Snapshot::default();
        snap.quotes.insert("hk00700".into(), quote("hk00700", 420.0));
        let view = compute(&data, &snap);
        assert_eq!(view.lines.len(), 1);
        assert_eq!(view.lines[0].market, "hk");
        assert!(view.lines[0].shares > 0.0);
    }

    #[test]
    fn zero_cost_position_is_kept() {
        // 打新 / 送股这类零成本持仓以前被 merge_positions 过滤掉，CLI 写进去
        // 之后账号页看不见
        let data = data_with(Some(Position {
            cost_price: 0.0,
            shares: 100.0,
        }));
        let mut snap = Snapshot::default();
        snap.quotes.insert("sh600000".into(), quote("sh600000", 8.0));
        let view = compute(&data, &snap);
        assert_eq!(view.lines.len(), 1);
        assert_eq!(view.lines[0].cost, 0);
        assert_eq!(view.pnl, 80_000);
    }
}
