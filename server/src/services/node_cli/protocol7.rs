//! Native Protocol 7 payments over HTTP. Ordering and settlement are separate.
use super::{is_block_hash, DeployInfo, NodeCliService, PreparedTransfer, TransferCompatibility};
use anyhow::{ensure, Context, Result};
use node_cli::{
    DeployOptions, Endpoint, NodeHttp, RhoValue, SignedDeploy, SigningKey, UnsignedDeploy,
};
use num_bigint::BigUint;
use serde_json::{json, Value};

fn balance_term(address: &str) -> Result<String> {
    node_cli::vault::validate_address(address)?;
    Ok(format!(
        r#"new return, wallet(`rho:rev:wallet`), reply in {{
  wallet!("balance", "{address}", *reply) |
  for (@answer <- reply) {{
    match answer {{
      (true, balance) => {{ return!(balance) }}
      _ => {{ return!(-1) }}
    }}
  }}
}}"#
    ))
}

// Recheck the ceiling at execution. The native wallet returns a small Int
// or a BigInt, so compare two BigInts even for an empty recipient.
fn transfer_term(to: &str, amount: &BigUint, ceiling: &BigUint) -> Result<String> {
    node_cli::vault::validate_address(to)?;
    node_cli::vault::validate_amount(amount)?;
    node_cli::vault::validate_amount(ceiling)?;
    ensure!(
        amount > &BigUint::default() && amount <= ceiling,
        "Invalid native payout limits"
    );
    let maximum_before = ceiling - amount;
    Ok(format!(
        r#"new wallet(`rho:rev:wallet`), sender(`rho:system:deployerId`),
  result(`rho:system:deployId`), balanceCh, transferCh in {{
  wallet!("balance", "{to}", *balanceCh) |
  for (@answer <- balanceCh) {{
    match answer {{
      (true, balance) => {{
        if (balance.toBigInt() <= {maximum_before}n) {{
          wallet!("transfer", (*sender, "{to}", {amount}n), *transferCh) |
          for (@reply <- transferCh) {{
            match reply {{
              (true, _) => {{ result!(true) }}
              _ => {{ result!(false) }}
            }}
          }}
        }} else {{ result!(false) }}
      }}
      _ => {{ result!(false) }}
    }}
  }}
}}"#
    ))
}

fn block_hash(block: &Value) -> Result<&str> {
    block["blockHash"]
        .as_str()
        .filter(|h| is_block_hash(h))
        .context("Invalid block hash")
}

fn native_reply(response: &Value, hash: &str) -> Result<Option<RhoValue>> {
    let block = &response["block"];
    ensure!(
        block_hash(block.get("blockInfo").unwrap_or(block))?.eq_ignore_ascii_case(hash),
        "Unexpected native post-state block"
    );
    let replies = response["expr"]
        .as_array()
        .context("Missing native replies")?;
    match replies.as_slice() {
        [] => Ok(None),
        [reply] => Ok(Some(RhoValue::from_node_json(reply)?)),
        _ => anyhow::bail!("Multiple native replies"),
    }
}

enum Receipt {
    Pending,
    Executed,
    Failed,
    Pruned,
}

fn receipt_status(r: &Value, id: &str, hash: &str) -> Result<Receipt> {
    ensure!(r["deployId"] == id, "Receipt deploy ID mismatch");
    match r["status"].as_str() {
        Some("pending" | "unknown" | "ordered" | "rejected") => Ok(Receipt::Pending),
        Some("executed" | "notRetained") => {
            ensure!(block_hash(r)? == hash, "Receipt ordering hash mismatch");
            if r["status"] == "notRetained" {
                return Ok(Receipt::Pruned);
            }
            let receipt = &r["receipt"];
            ensure!(
                receipt["commPhlo"].is_u64() && receipt["computePhlo"].is_u64(),
                "Incomplete execution receipt"
            );
            match receipt["outcome"].as_str() {
                Some("Completed") => Ok(Receipt::Executed),
                Some("NotRun") => Ok(Receipt::Pending),
                Some("Exhausted" | "UserFailure" | "Conflicted" | "Overdrawn" | "Voided") => {
                    Ok(Receipt::Failed)
                }
                _ => anyhow::bail!("Unknown execution outcome"),
            }
        }
        _ => anyhow::bail!("Unknown receipt status"),
    }
}

impl NodeCliService {
    pub(super) fn verify_profile(&self, prepared: &PreparedTransfer) -> Result<()> {
        let saved = prepared
            .compatibility
            .as_ref()
            .and_then(|c| c.native_genesis.as_ref());
        if self.config.protocol_version == 7 {
            ensure!(
                saved.is_some() && saved == self.config.genesis_hash.as_ref(),
                "Native journal genesis mismatch"
            );
        } else {
            ensure!(saved.is_none(), "Native claim requires Protocol 7");
        }
        Ok(())
    }

    async fn native_get(&self, endpoint: &Endpoint, path: &str) -> Result<Value> {
        let r = self
            .status_client
            .get(format!("{endpoint}/api/{path}"))
            .send()
            .await?;
        ensure!(
            r.status().is_success(),
            "Native query failed with HTTP {}",
            r.status()
        );
        Ok(r.json().await?)
    }

    async fn checked_native_status(&self, endpoint: &Endpoint, validator: bool) -> Result<Value> {
        let status = self.native_get(endpoint, "status").await?;
        ensure!(
            status["isReady"] == true
                && status["isValidator"] == validator
                && status["isReadOnly"] == !validator,
            "Native endpoint unavailable or wrong role"
        );
        ensure!(
            status["casperProtocolVersion"] == 7
                && status["accountingAuthorityVersion"] == 8
                && status["networkId"] == self.config.network_id
                && status["shardId"].as_str() == self.config.expected_shard_id.as_deref()
                && status["nativeTokenDecimals"] == self.config.native_token_decimals
                && status["nativeTokenSymbol"] == "ASI",
            "Incompatible native endpoint"
        );
        let zero = self.native_get(endpoint, "blocks/0/0").await?;
        let genesis = zero.get(0).context("No block zero")?;
        let genesis = genesis.get("blockInfo").unwrap_or(genesis);
        ensure!(
            genesis["blockNumber"] == 0
                && block_hash(genesis)?.eq_ignore_ascii_case(
                    self.config
                        .genesis_hash
                        .as_deref()
                        .context("No genesis pin")?
                ),
            "Native genesis mismatch"
        );
        Ok(status)
    }

    fn native_validator(&self) -> Result<Endpoint> {
        let [v] = self.node_sockets.as_slice() else {
            anyhow::bail!("Require one native validator")
        };
        Ok(Endpoint::parse(&format!(
            "http://{}:{}",
            v.host, v.http_port
        ))?)
    }

    pub(super) async fn prepare_native(&self, to: &str) -> Result<Vec<u8>> {
        let endpoint = self.native_validator()?;
        let status = self.checked_native_status(&endpoint, true).await?;
        let price = node_cli::vault::json_amount(&status["minPhloPrice"])
            .context("Invalid native price")?;
        let cap = status["maxPhloLimit"]
            .as_i64()
            .filter(|v| *v > 0)
            .context("Missing native phlo cap")?;
        let height = status["lastFinalizedBlockNumber"]
            .as_i64()
            .filter(|v| *v >= 0)
            .context("Missing finalized height")?;
        let options = DeployOptions {
            phlo_limit: self.config.deploy_phlo_limit.min(cap).try_into()?,
            phlo_price: price,
            ..Default::default()
        };
        let key = SigningKey::from_hex(
            self.config
                .private_key
                .as_ref()
                .context("Missing signing key")?
                .expose(),
        )?;
        let shard = self
            .config
            .expected_shard_id
            .as_ref()
            .context("Missing native shard")?;
        let term = transfer_term(
            to,
            &self.config.faucet_amount,
            &self.config.faucet_max_balance,
        )?;
        let signed = UnsignedDeploy::new(term, &options, height, shard)?.sign(key.secret_key());
        let identity = TransferCompatibility {
            native_genesis: self.config.genesis_hash.clone(),
            network_id: self.config.network_id.clone(),
            shard_id: shard.clone(),
            api_version: status["version"]["api"]
                .as_str()
                .context("Missing API version")?
                .to_owned(),
            native_token_decimals: self.config.native_token_decimals,
        };
        Ok(serde_json::to_vec(&PreparedTransfer {
            signed: signed.to_bytes(),
            endpoint: endpoint.to_string(),
            compatibility: Some(identity),
        })?)
    }

    pub(super) async fn submit_native(
        &self,
        prepared: &PreparedTransfer,
        deploy: &SignedDeploy,
    ) -> Result<()> {
        let endpoint = self.native_validator()?;
        let saved = prepared
            .compatibility
            .as_ref()
            .context("No native identity")?;
        ensure!(
            endpoint.to_string() == prepared.endpoint,
            "Native validator changed"
        );
        let status = self.checked_native_status(&endpoint, true).await?;
        ensure!(
            status["version"]["api"] == saved.api_version
                && status["shardId"] == saved.shard_id
                && status["networkId"] == saved.network_id
                && status["nativeTokenDecimals"] == saved.native_token_decimals,
            "Native validator identity changed"
        );
        NodeHttp::new(endpoint)?.submit(deploy).await?;
        Ok(())
    }

    async fn native_lfb(&self) -> Result<String> {
        let endpoint = self.observer.endpoint();
        self.checked_native_status(endpoint, false).await?;
        let b = self
            .native_get(endpoint, "last-finalized-block?view=summary")
            .await?;
        Ok(block_hash(b.get("blockInfo").unwrap_or(&b))?.to_owned())
    }

    async fn post_state(&self, method: &str, body: Value, hash: &str) -> Result<Option<RhoValue>> {
        let r = self
            .status_client
            .post(format!("{}/api/{method}", self.observer.endpoint()))
            .json(&body)
            .send()
            .await?;
        ensure!(
            r.status().is_success(),
            "Native read failed with HTTP {}",
            r.status()
        );
        native_reply(&r.json().await?, hash)
    }

    pub(super) async fn native_balance(
        &self,
        address: &str,
        settled: Option<&str>,
    ) -> Result<String> {
        let term = balance_term(address)?;
        let hash = match settled {
            Some(h) if is_block_hash(h) => h.to_owned(),
            Some(_) => anyhow::bail!("Invalid settlement hash"),
            None => self.native_lfb().await?,
        };
        let reply = self
            .post_state(
                "explore-deploy-by-block-hash",
                json!({"term":term,"blockHash":hash,"usePreStateHash":false}),
                &hash,
            )
            .await?
            .context("No native balance")?;
        Ok(reply.as_amount()?.to_string())
    }

    pub(super) async fn native_outcome(&self, id: &str) -> Result<(DeployInfo, Option<String>)> {
        ensure!(
            (100..=160).contains(&id.len()) && id.bytes().all(|c| c.is_ascii_hexdigit()),
            "Invalid deploy ID"
        );
        let endpoint = self.observer.endpoint();
        let lfb = self.native_lfb().await?;
        let mut finalization = self
            .observer
            .deploy_finalization_status(id)
            .await?
            .context("No finalization status")?;
        let mut proof = None;
        let mut error = None;
        let mut verdict = "Pending";
        if finalization.state == "Finalized" {
            let hash = finalization
                .latest_block_hash
                .as_deref()
                .filter(|h| is_block_hash(h))
                .context("Missing ordering hash")?;
            let receipt = self
                .native_get(endpoint, &format!("deploy/offered/{id}/receipt"))
                .await?;
            match receipt_status(&receipt, id, hash)? {
                Receipt::Pending => (),
                Receipt::Failed => error = Some("Native execution failed".to_owned()),
                // The receipt cache is bounded. An archived order still requires the
                // original ID, the same finalized hash and a durable payment reply.
                Receipt::Executed | Receipt::Pruned => {
                    let reply=self.post_state("data-at-name-by-block-hash",json!({
                        "name":{"UnforgDeploy":{"data":id}},"blockHash":lfb,"usePreStateHash":false
                    }),&lfb).await?;
                    match reply.as_ref().and_then(RhoValue::as_bool) {
                        Some(true) => {
                            verdict = "Finalized";
                            proof = Some(lfb);
                        }
                        Some(false) => error = Some("Native payment refused".to_owned()),
                        None => (),
                    }
                }
            }
        }
        if error.is_some() {
            verdict = "Failed";
        }
        finalization.state = verdict.to_owned();
        Ok((
            DeployInfo {
                finalization,
                errored: error.is_some(),
                system_deploy_error: error,
            },
            proof,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::AppConfig,
        services::{alerts::AlertService, metrics::Metrics},
        utils::NodeSocket,
    };
    use axum::{
        routing::{get, post},
        Json, Router,
    };
    use std::sync::{
        atomic::{AtomicU8, Ordering},
        Arc,
    };

    #[test]
    fn exact_terms_and_single_post_state_values() {
        let amount = BigUint::from(100u32) * BigUint::from(10u64.pow(18));
        let to = "1".repeat(52);
        let term = transfer_term(&to, &amount, &(&amount * 5u32)).unwrap();
        assert!(term.contains("balance.toBigInt() <= 400000000000000000000n"));
        assert!(term.contains("100000000000000000000n"));
        assert!(term.contains("rho:system:deployId"));
        assert!(balance_term("1111bad\"address").is_err());
        let hash = "a".repeat(64);
        let reply =
            json!({"block":{"blockHash":hash},"expr":[{"ExprBigInt":{"data":amount.to_string()}}]});
        assert_eq!(
            native_reply(&reply, &hash)
                .unwrap()
                .unwrap()
                .as_amount()
                .unwrap(),
            amount
        );
        assert!(native_reply(&reply, &"b".repeat(64)).is_err());
        assert!(native_reply(&json!({"block":{"blockHash":hash},"expr":[{},{}]}), &hash).is_err());
    }

    #[test]
    fn receipt_identity_and_execution_are_distinct() {
        let hash = "a".repeat(64);
        let mut r = json!({"deployId":"id","blockHash":hash,"status":"executed","receipt":{"commPhlo":1,"computePhlo":29,"outcome":"Completed"}});
        assert!(matches!(
            receipt_status(&r, "id", &hash).unwrap(),
            Receipt::Executed
        ));
        assert!(receipt_status(&r, "other", &hash).is_err());
        assert!(receipt_status(&r, "id", &"b".repeat(64)).is_err());
        r["receipt"]["outcome"] = "NotRun".into();
        assert!(matches!(
            receipt_status(&r, "id", &hash).unwrap(),
            Receipt::Pending
        ));
        r["receipt"]["outcome"] = "Exhausted".into();
        assert!(matches!(
            receipt_status(&r, "id", &hash).unwrap(),
            Receipt::Failed
        ));
        r["receipt"]["commPhlo"] = Value::Null;
        assert!(receipt_status(&r, "id", &hash).is_err());
    }

    #[tokio::test]
    async fn finalized_order_waits_for_a_positive_native_reply() {
        let stage = Arc::new(AtomicU8::new(0));
        let visible = stage.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let routes=Router::new()
            .route("/api/status",get(||async{Json(json!({
                "networkId":"test","shardId":"root","nativeTokenSymbol":"ASI",
                "casperProtocolVersion":7,"accountingAuthorityVersion":8,"nativeTokenDecimals":18,
                "isReady":true,"isValidator":false,"isReadOnly":true
            }))}))
            .route("/api/blocks/0/0", get(||async{Json(json!([{"blockInfo":{"blockNumber":0,"blockHash":"0".repeat(64)}}]))}))
            .route("/api/last-finalized-block",get(||async{Json(json!({"blockInfo":{"blockHash":"a".repeat(64)}}))}))
            .route("/api/deploy-finalization-status/{id}",get(||async{Json(json!({
                "state":"Finalized","latest_block_hash":"f".repeat(64),"rejection_count":0
            }))}))
            .route("/api/deploy/offered/{id}/receipt",get(||async{Json(json!({
                "deployId":"a".repeat(140),"status":"executed","blockHash":"f".repeat(64),
                "receipt":{"outcome":"Completed","computePhlo":100,"commPhlo":1}
            }))}))
            .route("/api/data-at-name-by-block-hash",post(move |Json(body):Json<Value>|async move{
                assert_eq!(body["name"]["UnforgDeploy"]["data"],"a".repeat(140));
                assert_eq!(body["blockHash"],"a".repeat(64));
                let reply=match visible.load(Ordering::SeqCst) {
                    0=>json!([]),
                    n=>json!([{"ExprBool":{"data":n==2}}])
                };
                Json(json!({"block":{"blockHash":"a".repeat(64)},"expr":reply}))
            }));
        let service = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let mut cfg = AppConfig::from_env().unwrap();
        cfg.protocol_version = 7;
        cfg.genesis_hash = Some("0".repeat(64));
        cfg.expected_shard_id = Some("root".into());
        cfg.network_id = "test".into();
        cfg.observer_host = "127.0.0.1".into();
        cfg.observer_http_port = port;
        cfg.node_sockets = vec![NodeSocket {
            host: "127.0.0.1".into(),
            http_port: port,
            grpc_port: 40401,
        }];
        let api = NodeCliService::new(
            cfg.clone(),
            AlertService::new(&cfg),
            Arc::new(Metrics::new()),
        )
        .unwrap();
        let id = "a".repeat(140);
        // The public poller must wait for the payment reply even when the
        // observer has already finalized the ordering block.
        let pending = api.get_deploy_info(id.clone()).await.unwrap();
        assert_eq!(pending.finalization.state, "Pending");
        assert!(api.cached_deploy_info(&id).is_none());
        for (i, expected) in ["Pending", "Failed", "Finalized"].into_iter().enumerate() {
            stage.store(i as u8, Ordering::SeqCst);
            let (info, proof) = api.native_outcome(&id).await.unwrap();
            assert_eq!(info.finalization.state, expected);
            assert_eq!(proof.is_some(), i == 2);
        }
        let paid = api.get_deploy_info(id.clone()).await.unwrap();
        assert_eq!(paid.finalization.state, "Finalized");
        assert_eq!(
            api.cached_deploy_info(&id).unwrap().finalization.state,
            "Finalized"
        );
        cfg.genesis_hash = Some("b".repeat(64));
        let wrong = NodeCliService::new(
            cfg.clone(),
            AlertService::new(&cfg),
            Arc::new(Metrics::new()),
        )
        .unwrap();
        assert!(wrong.native_outcome(&id).await.is_err());
        service.abort();
    }
}
