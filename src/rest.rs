#[cfg(feature = "signing")]
use std::str::FromStr;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(feature = "signing")]
use log::trace;
use reqwest::header::{HeaderMap, HeaderValue};
#[cfg(feature = "signing")]
use starknet_crypto::{Felt, get_public_key};
use tokio::sync::RwLock;

#[cfg(feature = "onboarding")]
use alloy_signer_local::PrivateKeySigner;
#[cfg(feature = "onboarding")]
use serde_json::Value;

use crate::error::{Error, Result};
#[cfg(feature = "onboarding")]
use crate::message::onboarding_headers;
#[cfg(feature = "signing")]
use crate::message::{
    account_address, auth_headers, cairo_short_string_to_felt, sign_modify_order, sign_order,
};
#[cfg(feature = "onboarding")]
use crate::onboarding::get_paradex_private_key;
#[cfg(feature = "signing")]
use crate::structs::JWTToken;
#[cfg(feature = "onboarding")]
use crate::structs::OnboardingRequest;
use crate::structs::{
    AccountInformation, AccountMarginConfigurations, AccountMarginUpdate,
    AccountMarginUpdateResponse, BBO, Balances, CancelByMarketResponse, CursorResult, Fill,
    FundingPayment, Kline, KlineParams, MarketStatic, MarketSummary, ModifyOrderRequest,
    OrderBookInteractiveResponse, OrderBookParams, OrderBookResponse, OrderRequest, OrderUpdate,
    OrderUpdates, Positions, RestError, ResultsContainer, SystemConfig, SystemState,
    SystemTimeResponse, Trade, Transfer, TransferStatus,
};
use crate::url::URL;

const JWT_UPDATE_INTERVAL: u64 = 240;

#[cfg(not(feature = "signing"))]
const SIGNING_FEATURE_DISABLED: &str = "the `signing` feature is not enabled; \
    rebuild with `--features signing` to use an L2 private key";

#[cfg_attr(not(feature = "signing"), allow(dead_code))]
enum Method<Body: serde::Serialize> {
    Get(Vec<(String, String)>),
    Post(Body),
    Put(Body),
    Delete,
}

/// Rest client following the paradex spec
/// The client does not need to be wrapped in an Rc or Arc to re-use. The client can instead be Cloned which will re-use the sample internal components which are already wrapped in Arc.
#[derive(Clone)]
pub struct Client {
    url: URL,
    client: reqwest::Client,
    // (chain id, secret key, account address); only present with `signing`.
    #[cfg(feature = "signing")]
    l2_chain_private_key_account: Option<(Felt, Felt, Felt)>,
    jwt: Arc<RwLock<(SystemTime, String)>>, // the current valid JWT and timestamp created
}

impl Client {
    /// Create a new Client instance
    ///
    /// # Parameters
    ///
    /// * `url` - A URL struct representing the base URL for the REST API
    /// * `l2_private_key_hex_str` - An optional string representing the private key for the L2 chain
    ///
    /// # Returns
    ///
    /// A Result with the new Client instance
    ///
    /// # Errors
    ///
    /// If the client cannot be created
    ///
    pub async fn new(url: URL, l2_private_key_hex_str: Option<String>) -> Result<Self> {
        Self::with_client(reqwest::Client::new(), url, l2_private_key_hex_str).await
    }

    /// Create a new Client instance given an Ethereum private key
    /// This will submit an onboarding request and should only need to be done once per private key
    #[cfg(feature = "onboarding")]
    pub async fn new_with_eth_private_key(
        url: URL,
        eth_private_key_hex_str: String,
        onboarding_request: Option<OnboardingRequest>,
    ) -> Result<Self> {
        Self::with_client_from_eth_private_key(
            reqwest::Client::new(),
            url,
            eth_private_key_hex_str,
            onboarding_request,
        )
        .await
    }

    /// Create a new client instance with a custom reqwest client
    ///
    /// # Parameters
    ///
    /// * `client` - A reqwest client
    /// * `url` - A URL struct representing the base URL for the REST API
    /// * `l2_private_key_hex_str` - An optional string representing the private key for the L2 chain
    ///
    /// # Returns
    ///
    /// A Result with the new Client instance
    ///
    /// # Errors
    ///
    /// If the client cannot be created
    ///
    #[allow(unused_mut)]
    pub async fn with_client(
        client: reqwest::Client,
        url: URL,
        l2_private_key_hex_str: Option<String>,
    ) -> Result<Self> {
        let mut new_client = Self {
            url,
            client,
            #[cfg(feature = "signing")]
            l2_chain_private_key_account: None,
            jwt: Arc::new(RwLock::new((UNIX_EPOCH, "".to_string()))),
        };
        #[cfg(feature = "signing")]
        if let Some(hex_str) = l2_private_key_hex_str {
            let secret_key = Felt::from_hex(hex_str.as_str())
                .map_err(|e| Error::StarknetError(e.to_string()))?;
            let public_key = get_public_key(&secret_key);
            let system_config = new_client.system_config().await?;

            let account = account_address(
                public_key,
                Felt::from_str(system_config.paraclear_account_proxy_hash.as_str())
                    .map_err(|e| Error::StarknetError(e.to_string()))?,
                Felt::from_str(system_config.paraclear_account_hash.as_str())
                    .map_err(|e| Error::StarknetError(e.to_string()))?,
            )?;

            let chain_id = cairo_short_string_to_felt(system_config.starknet_chain_id.as_str())?;

            new_client.l2_chain_private_key_account = Some((chain_id, secret_key, account));
        }
        #[cfg(not(feature = "signing"))]
        if l2_private_key_hex_str.is_some() {
            return Err(Error::StarknetError(SIGNING_FEATURE_DISABLED.to_string()));
        }
        Ok(new_client)
    }

    /// Create a new client instance from an Ethereum private key with a custom reqwest client
    /// This will submit an onboarding request and should only need to be done once per private key
    #[cfg(feature = "onboarding")]
    pub async fn with_client_from_eth_private_key(
        client: reqwest::Client,
        url: URL,
        eth_private_key_hex_str: String,
        onboarding_request: Option<OnboardingRequest>,
    ) -> Result<Self> {
        let eth_signer = PrivateKeySigner::from_str(eth_private_key_hex_str.as_str())
            .map_err(|e| Error::TypeConversionError(e.to_string()))?;

        let paradex_private_key = get_paradex_private_key(&eth_signer);
        let paradex_public_key_hex = get_public_key(&paradex_private_key).to_hex_string();
        let paradex_private_key_hex = paradex_private_key.to_hex_string();

        let client = Self::with_client(client, url, Some(paradex_private_key_hex.clone())).await?;

        let mut request = onboarding_request.unwrap_or_default();
        request.public_key = paradex_public_key_hex;

        let ethereum_account = format!("{:#x}", eth_signer.address());
        client.submit_onboarding(&ethereum_account, request).await?;

        Ok(client)
    }

    /// Get the Paradex system configuration
    ///
    /// # Returns
    ///
    /// A SystemConfig struct representing the system configuration
    ///
    /// # Errors
    ///
    /// If the system configuration cannot be retrieved
    pub async fn system_config(&self) -> Result<SystemConfig> {
        self.request(Method::Get::<()>(vec![]), "/v1/system/config".into(), None)
            .await
    }

    /// Get the Paradex system state
    ///
    /// # Returns
    ///
    /// A SystemState struct representing the system state
    ///
    /// # Errors
    ///
    /// If the system state cannot be retrieved
    pub async fn system_state(&self) -> Result<SystemState> {
        self.request(Method::Get::<()>(vec![]), "/v1/system/state".into(), None)
            .await
    }

    /// Get the Paradex system time
    ///
    /// # Returns
    ///
    /// A SystemTimeResponse struct representing the system time
    ///
    /// # Errors
    ///
    /// If the system time cannot be retrieved
    pub async fn system_time(&self) -> Result<SystemTimeResponse> {
        self.request(Method::Get::<()>(vec![]), "/v1/system/time".into(), None)
            .await
    }

    /// Get the list of markets on the exchange
    ///
    /// # Returns
    ///
    /// A vector of MarketStatic structs representing the markets
    ///
    /// # Errors
    ///
    /// If the markets cannot be retrieved
    pub async fn markets(&self) -> Result<Vec<MarketStatic>> {
        self.request(Method::Get::<()>(vec![]), "/v1/markets".into(), None)
            .await
            .map(|result_container: ResultsContainer<Vec<MarketStatic>>| result_container.results)
    }

    /// Get the list of markets summary on the exchange
    ///
    /// # Returns
    ///
    /// A vector of MarketSummary structs representing the market summaries
    ///
    /// # Errors
    ///
    /// If the markets cannot be retrieved
    pub async fn markets_summary(&self, market: String) -> Result<Vec<MarketSummary>> {
        self.request(
            Method::Get::<()>(vec![("market".to_string(), market)]),
            "/v1/markets/summary".into(),
            None,
        )
        .await
        .map(|result_container: ResultsContainer<Vec<MarketSummary>>| result_container.results)
    }

    /// Get the list of Klines for a symbol
    ///
    /// # Returns
    ///
    /// A vector of Kline structs representing the klines
    ///
    /// # Errors
    ///
    /// If the klines cannot be retrieved
    pub async fn klines(&self, params: KlineParams) -> Result<Vec<Kline>> {
        self.request(
            Method::Get::<()>(params.into()),
            "/v1/markets/klines".into(),
            None,
        )
        .await
        .map(|result_container: ResultsContainer<Vec<Kline>>| result_container.results)
    }

    /// Get snapshot of the orderbook for the given market
    ///
    /// # Returns
    ///
    /// An OrderBookResponse struct representing the orderbook
    ///
    /// # Errors
    ///
    /// If the orderbook cannot be retrieved
    pub async fn orderbook(
        &self,
        market: String,
        params: OrderBookParams,
    ) -> Result<OrderBookResponse> {
        self.request(
            Method::Get::<()>(params.into()),
            format!("/v1/orderbook/{}", market),
            None,
        )
        .await
    }

    /// Returns orderbook including RPI
    ///
    /// # Returns
    ///
    /// An OrderBookResponse struct representing the orderbook
    ///
    /// # Errors
    ///
    /// If the orderbook cannot be retrieved
    pub async fn orderbook_interactive(
        &self,
        market: String,
        params: OrderBookParams,
    ) -> Result<OrderBookInteractiveResponse> {
        self.request(
            Method::Get::<()>(params.into()),
            format!("/v1/orderbook/{market}/interactive"),
            None,
        )
        .await
    }

    /// Check if the client has a private key set allowing for private API calls
    ///
    /// # Returns
    ///
    /// A boolean indicating if the client has a private key set
    pub(crate) fn is_private(&self) -> bool {
        #[cfg(feature = "signing")]
        {
            self.l2_chain_private_key_account.is_some()
        }
        #[cfg(not(feature = "signing"))]
        {
            false
        }
    }

    /// Get the current JWT token
    /// If the token is expired, it will be refreshed
    ///
    /// # Returns
    ///
    /// A string representing the current JWT token
    ///
    /// # Errors
    ///
    /// If the token cannot be refreshed
    pub async fn jwt(&self) -> Result<String> {
        // Check if Invalid
        if self.check_jwt_expired().await {
            self.refresh_jwt(false).await?;
        }

        // Return JWT
        let lock = self.jwt.read().await;
        let (_ts, jwt) = &*lock;
        Ok(jwt.clone())
    }

    /// Check if the current JWT token is expired
    ///
    /// # Returns
    ///
    /// A boolean indicating if the token is expired
    async fn check_jwt_expired(&self) -> bool {
        // Read Lock to check if JWT is valid
        let lock = self.jwt.read().await;
        let (ts, _jwt) = &*lock;
        SystemTime::now()
            .duration_since(*ts)
            .map_or(true, |duration| duration.as_secs() > JWT_UPDATE_INTERVAL)
    }

    /// Refresh the current JWT token
    /// Allows for a force update to bypass the check for expired token
    ///
    /// # Parameters
    ///
    /// * `force_update` - A boolean indicating if the token should be updated regardless of expiration
    ///
    /// # Errors
    ///
    /// If the token cannot be refreshed
    pub async fn refresh_jwt(&self, force_update: bool) -> Result<()> {
        #[cfg(not(feature = "signing"))]
        {
            let _ = force_update;
            return Err(Error::StarknetError(SIGNING_FEATURE_DISABLED.to_string()));
        }
        #[cfg(feature = "signing")]
        {
            // Write Lock to update JWT
            let mut lock = self.jwt.write().await;

            // Recheck if JWT is expired after acquiring write lock to prevent multiple updates at once with async calls
            let is_jwt_expired = {
                let (ts, _jwt) = &*lock;
                SystemTime::now()
                    .duration_since(*ts)
                    .map_or(true, |duration| duration.as_secs() > JWT_UPDATE_INTERVAL)
            };

            // Update JWT if expired or forced update is requested
            if is_jwt_expired || force_update {
                let (l2_chain, secret_key, account) = self
                    .l2_chain_private_key_account
                    .as_ref()
                    .ok_or(Error::MissingPrivateKey)?;
                let (timestamp, headers) = auth_headers(l2_chain, secret_key, account)?;
                trace!("Auth Headers {headers:?}");
                let token = self
                    .request::<&'static str, JWTToken>(
                        Method::Post(""),
                        "/v1/auth".into(),
                        Some(headers),
                    )
                    .await
                    .map(|s| s.jwt_token)?;
                *lock = (timestamp, token);
            }
            Ok(())
        }
    }

    /// Submit onboarding information for the current client
    #[cfg(feature = "onboarding")]
    async fn submit_onboarding(
        &self,
        ethereum_account: &str,
        request: OnboardingRequest,
    ) -> Result<()> {
        let (l2_chain, secret_key, account) = self
            .l2_chain_private_key_account
            .as_ref()
            .ok_or(Error::MissingPrivateKey)?;
        let headers = onboarding_headers(ethereum_account, l2_chain, secret_key, account)?;

        match self
            .request::<_, Value>(
                Method::Post(request),
                "/v1/onboarding".into(),
                Some(headers),
            )
            .await
        {
            Ok(_) => Ok(()),
            Err(Error::RestEmptyResponse) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Get the current BBO for a market
    ///
    /// # Parameters
    ///
    /// * `market_symbol` - A string representing the market symbol
    ///
    /// # Returns
    ///
    /// A BBO struct representing the best bid and offer for the market
    ///
    /// # Errors
    ///
    /// If the BBO cannot be retrieved
    pub async fn bbo(&self, market_symbol: String) -> Result<BBO> {
        self.request(
            Method::Get::<()>(vec![]),
            format!("/v1/bbo/{market_symbol}"),
            None,
        )
        .await
    }

    /// Create an order on the exchange
    ///
    /// # Parameters
    ///
    /// * `order_request` - An OrderRequest struct representing the order to be created
    ///
    /// # Returns
    ///
    /// An OrderUpdate struct representing the order that was created
    ///
    /// # Errors
    ///
    /// If the order cannot be created
    pub async fn create_order(&self, order_request: OrderRequest) -> Result<OrderUpdate> {
        #[cfg(not(feature = "signing"))]
        {
            let _ = order_request;
            return Err(Error::StarknetError(SIGNING_FEATURE_DISABLED.to_string()));
        }
        #[cfg(feature = "signing")]
        {
            let signature_timestamp_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|e| Error::TimeError(e.to_string()))?
                .as_millis();

            let (l2_chain, secret_key, account) = self
                .l2_chain_private_key_account
                .as_ref()
                .ok_or(Error::MissingPrivateKey)?;

            let signature = sign_order(
                &order_request,
                secret_key,
                signature_timestamp_ms,
                *l2_chain,
                *account,
            )?;

            let order =
                order_request.into_order([signature.r, signature.s], signature_timestamp_ms);

            self.request_auth(Method::Post(order), "/v1/orders".into())
                .await
        }
    }

    /// Create an order on the exchange
    ///
    /// # Parameters
    ///
    /// * `order_request` - An OrderRequest struct representing the order to be created
    ///
    /// # Returns
    ///
    /// An OrderUpdate struct representing the order that was created
    ///
    /// # Errors
    ///
    /// If the order cannot be created
    pub async fn update_account_margin(
        &self,
        market: String,
        account_margin_update: AccountMarginUpdate,
    ) -> Result<AccountMarginUpdateResponse> {
        self.request_auth(
            Method::Post(account_margin_update),
            format!("/v1/account/margin/{market}"),
        )
        .await
    }

    pub async fn modify_order(
        &self,
        modify_order_request: ModifyOrderRequest,
    ) -> Result<OrderUpdate> {
        #[cfg(not(feature = "signing"))]
        {
            let _ = modify_order_request;
            return Err(Error::StarknetError(SIGNING_FEATURE_DISABLED.to_string()));
        }
        #[cfg(feature = "signing")]
        {
            let signature_timestamp_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|e| Error::TimeError(e.to_string()))?
                .as_millis();

            let (l2_chain, secret_key, account) = self
                .l2_chain_private_key_account
                .as_ref()
                .ok_or(Error::MissingPrivateKey)?;

            let signature = sign_modify_order(
                &modify_order_request,
                secret_key,
                signature_timestamp_ms,
                *l2_chain,
                *account,
            )?;

            let modify_order = modify_order_request
                .into_modify_order([signature.r, signature.s], signature_timestamp_ms);

            let path = format!("/v1/orders/{}", modify_order.id);
            self.request_auth(Method::Put(modify_order), path).await
        }
    }

    /// Cancel an order on the exchange by order ID
    ///
    /// # Parameters
    ///
    /// * `order_id` - A string representing the order ID to be cancelled
    ///
    /// # Returns
    ///
    /// A Result indicating success or failure
    ///
    /// # Errors
    ///
    /// If the order cannot be cancelled
    pub async fn cancel_order(&self, order_id: String) -> Result<()> {
        match self
            .request_auth::<(), ()>(Method::Delete, format!("/v1/orders/{order_id}"))
            .await
        {
            Ok(_) => Ok(()),
            Err(Error::RestEmptyResponse) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Cancel an order on the exchange by client ID
    ///
    /// # Parameters
    ///
    /// * `client_order_id` - A string representing the client order ID to be cancelled
    ///
    /// # Returns
    ///
    /// A Result indicating success or failure
    ///
    /// # Errors
    ///
    /// If the order cannot be cancelled
    pub async fn cancel_order_by_client_id(&self, client_order_id: String) -> Result<()> {
        self.cancel_order_by_client_id_with_market(client_order_id, None)
            .await
    }

    /// Cancel an order on the exchange by client ID, optionally scoped to a market.
    ///
    /// This maps to `DELETE /v1/orders/by_client_id/{client_id}` with optional `?market=...`.
    ///
    /// # Parameters
    ///
    /// * `client_order_id` - A string representing the client order ID to be cancelled
    /// * `market` - Optional market symbol to scope the cancel request
    ///
    /// # Returns
    ///
    /// A Result indicating success or failure
    ///
    /// # Errors
    ///
    /// If the order cannot be cancelled
    pub async fn cancel_order_by_client_id_with_market(
        &self,
        client_order_id: String,
        market: Option<String>,
    ) -> Result<()> {
        let path = if let Some(market) = market {
            format!("/v1/orders/by_client_id/{client_order_id}?market={market}")
        } else {
            format!("/v1/orders/by_client_id/{client_order_id}")
        };

        match self.request_auth::<(), ()>(Method::Delete, path).await {
            Ok(_) => Ok(()),
            Err(Error::RestEmptyResponse) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Cancel all orders on the exchange
    ///
    /// # Returns
    ///
    /// A vector of strings representing the order IDs that were cancelled
    ///
    /// # Errors
    ///
    /// If the orders cannot be cancelled
    pub async fn cancel_all_orders(&self) -> Result<Vec<String>> {
        self.request_auth(Method::Delete::<()>, "/v1/orders".into())
            .await
    }

    /// Cancel all orders on the exchange for a specific market
    ///
    /// # Parameters
    ///
    /// * `market` - A string representing the market symbol to cancel orders for
    ///
    /// # Returns
    ///
    /// A vector of strings representing the order IDs that were cancelled
    ///
    /// # Errors
    ///
    /// If the orders cannot be cancelled
    pub async fn cancel_all_orders_for_market(
        &self,
        market: String,
    ) -> Result<CancelByMarketResponse> {
        self.request_auth(Method::Delete::<()>, format!("/v1/orders/?market={market}"))
            .await
    }

    /// Get all open orders
    ///
    /// # Returns
    ///
    /// An OrderUpdates struct representing the open orders
    ///
    /// # Errors
    ///
    /// If open orders cannot be retrieved
    pub async fn open_orders(&self) -> Result<OrderUpdates> {
        self.request_auth(Method::Get::<()>(vec![]), "/v1/orders".into())
            .await
    }

    /// Get the Account Information
    ///
    /// # Returns
    ///
    /// An AccountInformation struct representing the account information
    ///
    /// # Errors
    ///
    /// If the account information cannot be retrieved
    pub async fn account_information(&self) -> Result<AccountInformation> {
        self.request_auth(Method::Get::<()>(vec![]), "/v1/account".into())
            .await
    }

    /// Get the Account margin configuration for a specific market
    ///
    /// # Parameters
    ///
    /// * `market` - A string representing the market symbol
    ///
    /// # Returns
    ///
    /// An AccountMarginConfigurations struct representing the account margin configuration
    ///
    /// # Errors
    ///
    /// If the account information cannot be retrieved
    pub async fn account_margin_configuration(
        &self,
        market: String,
    ) -> Result<AccountMarginConfigurations> {
        let params = vec![("market".to_string(), market)];
        self.request_auth(Method::Get::<()>(params), "/v1/account/margin".into())
            .await
    }

    /// Get the balances for the account
    ///
    /// # Returns
    ///
    /// A Balances struct representing the account balances
    ///
    /// # Errors
    ///
    /// If the balances cannot be retrieved
    pub async fn balance(&self) -> Result<Balances> {
        self.request_auth(Method::Get::<()>(vec![]), "/v1/balance".into())
            .await
    }

    /// Get the positions for the account
    ///
    /// # Returns
    ///
    /// A Positions struct representing the account positions
    ///
    /// # Errors
    ///
    /// If the positions cannot be retrieved
    pub async fn positions(&self) -> Result<Positions> {
        self.request_auth(Method::Get::<()>(vec![]), "/v1/positions".into())
            .await
    }

    pub async fn fills(
        &self,
        market: Option<String>,
        start: Option<chrono::DateTime<chrono::Utc>>,
        end: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<Vec<Fill>> {
        let filters = market.map(|market| vec![("market".to_string(), market)]);

        self.request_cursor("/v1/fills".to_string(), filters, start, end, true)
            .await
    }

    pub async fn transfers(
        &self,
        status: Option<TransferStatus>,
        start: Option<chrono::DateTime<chrono::Utc>>,
        end: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<Vec<Transfer>> {
        let filters = status.map(|status| vec![("status".to_string(), format!("{status:?}"))]);

        self.request_cursor("/v1/transfers".to_string(), filters, start, end, true)
            .await
    }

    pub async fn funding_payments(
        &self,
        market: Option<String>,
        start: Option<chrono::DateTime<chrono::Utc>>,
        end: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<Vec<FundingPayment>> {
        let filters = market.map(|market| vec![("market".to_string(), market)]);

        self.request_cursor(
            "/v1/funding/payments".to_string(),
            filters,
            start,
            end,
            true,
        )
        .await
    }

    pub async fn trade_tape(
        &self,
        market: Option<String>,
        start: Option<chrono::DateTime<chrono::Utc>>,
        end: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<Vec<Trade>> {
        let filters = market.map(|market| vec![("market".to_string(), market)]);

        self.request_cursor("/v1/trades".to_string(), filters, start, end, false)
            .await
    }

    /// Perform a cursor-based REST API request with optional filters.
    ///
    /// * `filters` - Additional query parameters such as market.
    pub async fn request_cursor<T: for<'de> serde::Deserialize<'de>>(
        &self,
        path: String,
        filters: Option<Vec<(String, String)>>,
        start: Option<chrono::DateTime<chrono::Utc>>,
        end: Option<chrono::DateTime<chrono::Utc>>,
        use_auth: bool,
    ) -> Result<Vec<T>> {
        let mut result = Vec::new();
        let mut cursor: Option<String> = None;
        let filters = filters.unwrap_or_default();
        loop {
            let mut params: Vec<(String, String)> =
                vec![("page_size".to_string(), "5000".to_string())];
            params.extend(filters.iter().cloned());
            if let Some(start_time) = start {
                params.push((
                    "start_at".to_string(),
                    start_time.timestamp_millis().to_string(),
                ));
            }
            if let Some(end_time) = end {
                params.push((
                    "end_at".to_string(),
                    end_time.timestamp_millis().to_string(),
                ));
            }
            if let Some(token) = &cursor {
                params.push(("cursor".to_string(), token.clone()));
            }
            let intermediate: CursorResult<T> = if use_auth {
                self.request_auth(Method::Get::<()>(params), path.clone())
                    .await?
            } else {
                self.request(Method::Get::<()>(params), path.clone(), None)
                    .await?
            };
            result.extend(intermediate.results);

            if let Some(next) = &intermediate.next {
                cursor = Some(next.clone());
            } else {
                break;
            }
        }
        Ok(result)
    }

    /// Perform a REST API request with authentication headers
    ///
    /// # Parameters
    ///
    /// * `method` - A Method enum representing the HTTP method to use
    /// * `path` - A string representing the path to the API endpoint
    /// * `body` - An optional serializable object representing the request body
    ///
    /// # Returns
    ///
    /// A Result with the deserialized response object
    ///
    /// # Errors
    ///
    /// If the request cannot be completed
    async fn request_auth<B: serde::Serialize, T: for<'de> serde::Deserialize<'de>>(
        &self,
        method: Method<B>,
        path: String,
    ) -> Result<T> {
        let jwt = self.jwt().await?;
        let mut header_map: HeaderMap<HeaderValue> = HeaderMap::with_capacity(1);
        header_map.insert("Authorization", format!("Bearer {jwt}").parse().unwrap());
        self.request(method, path, Some(header_map)).await
    }

    /// Perform a REST API request with optional additional headers
    ///
    /// # Parameters
    ///
    /// * `method` - A Method enum representing the HTTP method to use
    /// * `path` - A string representing the path to the API endpoint
    /// * `body` - An optional serializable object representing the request body
    /// * `additional_headers` - An optional HeaderMap representing additional headers to include
    ///
    /// # Returns
    ///
    /// A Result with the deserialized response object
    ///
    /// # Errors
    ///
    /// If the request cannot be completed
    async fn request<B: serde::Serialize, T: for<'de> serde::Deserialize<'de>>(
        &self,
        method: Method<B>,
        path: String,
        additional_headers: Option<HeaderMap<HeaderValue>>,
    ) -> Result<T> {
        let url = format!("{}{path}", self.url.rest());

        let mut request = match method {
            Method::Get(params) => self.client.get(url).query(&params),
            Method::Post(body) => self.client.post(url).json(&body),
            Method::Put(body) => self.client.put(url).json(&body),
            Method::Delete => self.client.delete(url),
        };

        request = request.header("Accept", "application/json");

        if let Some(headers) = additional_headers {
            request = request.headers(headers);
        }

        let result = request
            .send()
            .await
            .map_err(|e| Error::RestError(e.to_string()))?;
        let status = result.status();
        let text = result
            .text()
            .await
            .map_err(|e| Error::RestError(e.to_string()))?;

        if status.is_success() {
            if text.is_empty() {
                Err(Error::RestEmptyResponse)
            } else {
                Ok(serde_json::from_str::<T>(&text).map_err(|e| {
                    Error::DeserializationError(format!("Text: {text} Error: {e:?}"))
                })?)
            }
        } else if text.is_empty() {
            Err(Error::HTTPError {
                status_code: status,
            })
        } else {
            let paradex_error = serde_json::from_str::<RestError>(&text)
                .map_err(|e| Error::DeserializationError(format!("Text: {text} Error: {e:?}")))?;
            Err(Error::ParadexError {
                status_code: status,
                error: paradex_error.error,
                message: paradex_error.message,
            })
        }
    }
}
