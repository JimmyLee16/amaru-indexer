// Copyright 2026 PRAGMA
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Full transaction detail extraction from a raw block body in the chain database.
//!
//! The SQLite index knows which slot created any output of a transaction, and the chain
//! database stores the full block body for that slot — so every detail of the transaction
//! (inputs, outputs, fee, mint, collateral) is recoverable locally without any external API.
//! Inputs are reported as bare out-references; resolving them to addresses and amounts is a
//! pure SQLite lookup away for the caller.

use std::path::Path;

use amaru_kernel::{AssetName, HeaderHash, TransactionInput, Value};
use amaru_ouroboros_traits::BaseReadChainStore;
use amaru_stores::rocksdb::{RocksDbConfig, consensus::RocksDBStore};
use anyhow::{Context, bail};
use rusqlite::Connection;

use crate::address::extract_address_info;

/// Locate the block that created any output of `tx_hash` via the SQLite index, load that
/// block from the chain database and render the matching transaction as a JSON report.
pub fn query_tx(chain_dir: &Path, sqlite_path: &Path, tx_hash_hex: &str) -> anyhow::Result<serde_json::Value> {
    let tx_hash_bytes =
        hex::decode(tx_hash_hex).with_context(|| format!("transaction hash {tx_hash_hex} is not valid hex"))?;
    if tx_hash_bytes.len() != 32 {
        bail!("transaction hash has {} bytes instead of 32", tx_hash_bytes.len());
    }

    let conn = Connection::open(sqlite_path).with_context(|| format!("open SQLite index {}", sqlite_path.display()))?;

    // Any output row of the transaction reveals the slot of its block; outputs of one
    // transaction always share the same created_slot.
    let created_slot: Option<i64> = conn
        .query_row(
            "SELECT created_slot FROM utxos WHERE tx_hash = ?1 LIMIT 1",
            rusqlite::params![tx_hash_bytes],
            |row| row.get(0),
        )
        .ok();
    let created_slot = created_slot.with_context(|| {
        format!("transaction {tx_hash_hex} created no indexed output - unknown or zero-output transaction")
    })?;

    let (block_hash_bytes, height, epoch): (Vec<u8>, i64, i64) = conn
        .query_row("SELECT hash, height, epoch FROM blocks WHERE slot = ?1", rusqlite::params![created_slot], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .with_context(|| format!("no indexed block at slot {created_slot}"))?;
    if block_hash_bytes.len() != 32 {
        bail!("indexed block hash has {} bytes instead of 32", block_hash_bytes.len());
    }

    let chain = RocksDBStore::open_for_readonly(&RocksDbConfig::new(chain_dir.to_path_buf()))
        .map_err(|error| anyhow::anyhow!("open chain database read-only: {error}"))?;
    let block_hash = HeaderHash::try_from(block_hash_bytes.as_slice()).context("indexed block hash invalid")?;
    let raw_block = chain.load_block(&block_hash).context("read block from chain store")?.ok_or_else(|| {
        anyhow::anyhow!("block body {} is missing from the chain store", hex::encode(block_hash_bytes.as_slice()))
    })?;
    let block = raw_block.decode().context("decode block body")?;

    for (tx_index, body) in block.transaction_bodies.iter().enumerate() {
        let id = body.id();
        if id.as_ref() as &[u8] != tx_hash_bytes.as_slice() {
            continue;
        }
        let tx_index_u16 = u16::try_from(tx_index).context("transaction index does not fit u16")?;
        let invalid = block.invalid_transactions.contains(&tx_index_u16);

        let inputs = body.inputs.iter().map(input_json).collect::<Vec<_>>();
        let reference_inputs = body
            .reference_inputs
            .as_ref()
            .map(|set| set.iter().map(input_json).collect::<Vec<_>>())
            .unwrap_or_default();
        let collateral =
            body.collateral.as_ref().map(|set| set.iter().map(input_json).collect::<Vec<_>>()).unwrap_or_default();

        let mut outputs = Vec::new();
        let mut total_output: u64 = 0;
        for (index, output) in body.outputs.iter().enumerate() {
            let (lovelace, assets) = output_assets(&output.value);
            total_output += lovelace;
            outputs.push(serde_json::json!({
                "index": index,
                "address": extract_address_info(&output.address).address_text,
                "lovelace": lovelace,
                "assets": assets,
                "datum_hash": matches!(output.datum, amaru_kernel::MemoizedDatum::Hash(_)),
                "inline_datum": matches!(output.datum, amaru_kernel::MemoizedDatum::Inline(_)),
                "script_ref": output.script.is_some(),
            }));
        }

        // Invalid transactions consume collateral instead of regular inputs and may return
        // change at the first index past the regular outputs.
        let collateral_return = body.collateral_return.as_ref().map(|output| {
            let (lovelace, assets) = output_assets(&output.value);
            serde_json::json!({
                "address": extract_address_info(&output.address).address_text,
                "lovelace": lovelace,
                "assets": assets,
            })
        });

        let mint = body
            .mint
            .as_ref()
            .map(|mint| {
                mint.iter()
                    .flat_map(|(policy, assets)| {
                        assets.iter().map(move |(name, quantity)| {
                            serde_json::json!({
                                "policy": hex::encode(policy.as_ref() as &[u8]),
                                "name_hex": hex::encode(name.as_slice()),
                                "name": asset_name_text(name),
                                "quantity": i64::from(quantity),
                            })
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        let certificates = body.certificates.as_ref().map(|certs| certs.as_ref().len()).unwrap_or(0);
        let has_withdrawals = body.withdrawals.is_some();

        return Ok(serde_json::json!({
            "tx_hash": tx_hash_hex,
            "block": {
                "hash": hex::encode(block_hash_bytes.as_slice()),
                "height": height,
                "slot": created_slot,
                "epoch": epoch,
            },
            "tx_index_in_block": tx_index,
            "valid": !invalid,
            "size_bytes": body.len(),
            "fee_lovelace": body.fee,
            "total_output_lovelace": total_output,
            "inputs": inputs,
            "reference_inputs": reference_inputs,
            "collateral": collateral,
            "collateral_return": collateral_return,
            "outputs": outputs,
            "mint": mint,
            "certificates": certificates,
            "withdrawals": has_withdrawals,
            "has_metadata": body.auxiliary_data_hash.is_some(),
            "validity_start": body.validity_interval_start.map(|slot| slot.as_u64()),
            "validity_end": body.validity_interval_end.map(|slot| slot.as_u64()),
        }));
    }

    bail!("transaction {tx_hash_hex} not found inside the block that created its outputs")
}

fn input_json(input: &TransactionInput) -> serde_json::Value {
    serde_json::json!({
        "tx_hash": hex::encode(input.transaction_id.as_ref() as &[u8]),
        "index": input.index,
    })
}

/// Split an output value into its lovelace amount and the flat asset list.
fn output_assets(value: &Value) -> (u64, Vec<serde_json::Value>) {
    match value {
        Value::Coin(lovelace) => (*lovelace, Vec::new()),
        Value::Multiasset(lovelace, multiasset) => {
            let assets = multiasset
                .iter()
                .flat_map(|(policy, assets)| {
                    assets.iter().map(move |(name, quantity)| {
                        serde_json::json!({
                            "policy": hex::encode(policy.as_ref() as &[u8]),
                            "name_hex": hex::encode(name.as_slice()),
                            "name": asset_name_text(name),
                            "quantity": u64::from(quantity),
                        })
                    })
                })
                .collect();
            (*lovelace, assets)
        }
    }
}

/// Human-readable asset label when the on-chain name is valid UTF-8 text.
fn asset_name_text(name: &AssetName) -> Option<String> {
    let bytes = name.as_slice();
    if bytes.is_empty() {
        return None;
    }
    std::str::from_utf8(bytes).ok().filter(|text| text.chars().all(|c| !c.is_control())).map(str::to_string)
}
