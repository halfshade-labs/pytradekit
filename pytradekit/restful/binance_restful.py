import asyncio
from copy import deepcopy
from decimal import Decimal
from typing import Any, Dict, Optional, Tuple
from urllib.parse import urlencode
import ssl
import time

import httpx
import requests
from requests.adapters import BaseAdapter, HTTPAdapter
from urllib3.exceptions import ProtocolError, SSLError as Urllib3SSLError
from urllib3.util.retry import Retry
import base64

from cryptography.hazmat.primitives import serialization
from nacl.signing import SigningKey

from pytradekit.utils import time_handler
from pytradekit.utils.dynamic_types import HttpMmthod, RestfulRequestsAttribute, BinanceAuxiliary, BinanceRestful, InstCodeType
from pytradekit.utils.exceptions import ExchangeException, MinNotionalException, LotSizeException, InsufficientBalanceException
from pytradekit.utils.tools import async_retry_decorator
from pytradekit.utils.static_types import FeeStructureKey

# Signed-request validity window. BN's server default is 5000ms; incident-time
# latency spikes (retry storms, event-loop congestion) pushed requests past it
# and hedge orders died with -1021 while positions sat unprotected (CEA #447).
RECVWINDOW = 10000
RETRY_TIMES = 10
RETRY_INTERVAL = 5

# 同步 HTTP 重试配置：BN 服务端会主动关闭 idle ≥ 60s 的 keep-alive 连接，
# 长生命周期复用 session 时下次请求会拿到死 socket 触发 RemoteDisconnected。
# 仅对 GET 自动重试，避免 POST/DELETE（下单/撤单）被重复执行。
SYNC_HTTP_TIMEOUT = (5, 30)  # (connect, read)
_POSITION_CLOCK_TIMEOUT = (1, 1)
_POSITION_CLOCK_MAX_RTT_NS = 1_000_000_000
_SIGNED_GET_TRANSPORT_HEADER = 'X-PTK-Signed-Get-Transport'
_SIGNED_GET_TRANSPORT_VALUE = 'single-attempt'


def _create_sync_retry() -> Retry:
    return Retry(
        total=3, connect=3, read=3,
        backoff_factor=0.3,
        status_forcelist=[502, 503, 504],
        allowed_methods=frozenset(['GET']),
        raise_on_status=False,
    )


def _get_transport_cause(error: BaseException) -> BaseException:
    cause = error
    for _ in range(4):
        nested = (getattr(cause, 'reason', None)
                  or getattr(cause, 'original_error', None)
                  or cause.__cause__)
        if not isinstance(nested, BaseException) and cause.args:
            nested = cause.args[0]
        if not isinstance(nested, BaseException) or nested is cause:
            break
        cause = nested
    return cause


class _SignedGetAdapterRouter(BaseAdapter):
    """Keep signed GET replay above signing without mutating shared adapters."""

    def __init__(self) -> None:
        self.signed_get_adapter = HTTPAdapter(
            max_retries=0, pool_connections=10, pool_maxsize=20,
        )
        self.fallback_adapter = HTTPAdapter(
            max_retries=_create_sync_retry(),
            pool_connections=10, pool_maxsize=20,
        )

    def send(self, request: requests.PreparedRequest, **kwargs: Any) -> requests.Response:
        adapter = self.fallback_adapter
        marker = request.headers.pop(_SIGNED_GET_TRANSPORT_HEADER, None)
        if request.method == 'GET' and marker == _SIGNED_GET_TRANSPORT_VALUE:
            adapter = self.signed_get_adapter
        return adapter.send(request, **kwargs)

    def close(self) -> None:
        self.signed_get_adapter.close()
        self.fallback_adapter.close()


class BinanceClient:
    def __init__(self, logger, key=None, secret=None, passphrase=None, account_id=None, is_perp=False, is_alpha=False):
        self.api_key = key
        if secret is not None:
            self.secret_key = self._decrypt_private_key(secret, passphrase)
        self.passphrase = passphrase
        self.account_id = account_id
        self.session = requests.session()
        adapter = _SignedGetAdapterRouter()
        self.session.mount('https://', adapter)
        self.session.mount('http://', adapter)
        self.logger = logger
        if is_perp:
            self._url = BinanceAuxiliary.perp_url.value
        elif is_alpha:
            self._url = BinanceAuxiliary.alpha_url.value
        else:
            self._url = BinanceAuxiliary.url.value

    def _decrypt_private_key(self, private_pem: str, password: str = None) -> str:

        private_key = serialization.load_pem_private_key(
            private_pem.encode(),
            password=password.encode() if password else None,
        )

        raw_private_bytes = private_key.private_bytes(
            encoding=serialization.Encoding.Raw,
            format=serialization.PrivateFormat.Raw,
            encryption_algorithm=serialization.NoEncryption(),
        )

        private_key_b64 = base64.b64encode(raw_private_bytes).decode("utf-8")
        return private_key_b64

    def request(self, method, url, params=None, use_sign=True):
        diagnostic_url = url.partition('?')[0] if use_sign else url
        position_retry_id = None
        try:
            # A call must opt in explicitly; Session defaults cannot select
            # single-attempt transport for unsigned requests or writes.
            headers = {_SIGNED_GET_TRANSPORT_HEADER: None}
            if use_sign:
                headers["X-MBX-APIKEY"] = self.api_key

            if method == "GET" and use_sign:
                resp, position_retry_id = self._request_signed_get(url, params)
            elif method == "GET":
                resp = self.session.get(url, headers=headers, params=params, timeout=SYNC_HTTP_TIMEOUT)
            elif method == "POST":
                resp = self.session.post(url, headers=headers, data=params, timeout=SYNC_HTTP_TIMEOUT)
            elif method == "DELETE":
                resp = self.session.delete(url, headers=headers, data=params, timeout=SYNC_HTTP_TIMEOUT)
            else:
                raise ExchangeException(f"Unsupported HTTP method: {method}")

            if resp.status_code in [418, 429]:
                if position_retry_id is not None:
                    self._log_position_clock_result(position_retry_id, 'http_rejected', resp.status_code)
                retry_after = int(resp.headers.get("Retry-After", 1))
                self.logger.info(f"Request rate limited: {resp.text}, retry after {retry_after}s")
                time.sleep(retry_after)
                return None

            # Check for non-2xx status codes
            if not resp.ok:
                if position_retry_id is not None:
                    self._log_position_clock_result(position_retry_id, 'http_rejected', resp.status_code)
                error_msg = f"HTTP {resp.status_code} error for {method} {diagnostic_url}"
                try:
                    error_body = resp.text[:500]  # Limit error message length
                    self.logger.error(f"{error_msg}, response: {error_body}")
                except Exception:
                    self.logger.error(f"{error_msg}, failed to read response body")
                raise ExchangeException(f"{error_msg}")

            # Try to parse JSON response
            try:
                result = resp.json()
            except ValueError as json_err:
                if position_retry_id is not None:
                    self._log_position_clock_result(position_retry_id, 'invalid_json', resp.status_code)
                error_msg = f"Failed to parse JSON response for {method} {diagnostic_url}, status: {resp.status_code}"
                response_text = resp.text[:500]  # Limit error message length
                self.logger.error(f"{error_msg}, response body: {response_text}")
                raise ExchangeException(f"{error_msg}") from json_err
            if position_retry_id is not None:
                outcome = 'success' if resp.status_code == 200 and isinstance(result, list) else 'unexpected_response'
                self._log_position_clock_result(position_retry_id, outcome, resp.status_code)
            return result
        except ExchangeException:
            raise
        except Exception as e:
            if method == 'GET' and use_sign:
                cause_name = type(_get_transport_cause(e)).__name__
                self.logger.error(
                    f'Signed GET failed: {type(e).__name__}, cause: {cause_name}',
                )
                raise ExchangeException(
                    f'Request error {method} {diagnostic_url} ({cause_name})',
                ) from None
            self.logger.exception(e)
            raise ExchangeException(f"Request error {method} {url}") from e

    def _request_signed_get(
        self, url: str, params: Optional[Dict[str, Any]],
    ) -> Tuple[requests.Response, Optional[int]]:
        retry = _create_sync_retry()
        max_attempts = retry.total + 1
        original_params = deepcopy(params or {})
        for attempt in range(max_attempts):
            # Normalize only this GET attempt; legacy first-sign callers retain
            # their existing in-place encoding, including nullable values.
            signed_params = {
                name: ([item for item in value if item is not None]
                       if isinstance(value, (list, tuple)) else value)
                for name, value in original_params.items()
                if name != 'signature' and value is not None
            }
            self._sign_parameters(signed_params, self.get_timestamp())
            try:
                response = self._send_signed_get(url, signed_params)
            except (requests.exceptions.ConnectionError, requests.exceptions.Timeout) as error:
                cause = _get_transport_cause(error)
                if (isinstance(error, requests.exceptions.SSLError)
                        or isinstance(cause, (ssl.SSLError, Urllib3SSLError, ValueError))
                        or attempt == max_attempts - 1):
                    raise
                retry = retry.increment(
                    method='GET', error=ProtocolError('Transient signed GET failure'),
                )
                retry.sleep()
                continue
            should_retry = retry.is_retry(
                'GET', response.status_code,
                has_retry_after=bool(response.headers.get('Retry-After')),
            )
            if not should_retry or attempt == max_attempts - 1:
                response = self._consume_signed_get_response(response)
                if attempt < max_attempts - 1 and self._is_position_clock_rejection(url, response):
                    return self._recover_position_query_clock(url, signed_params, response)
                return response, None
            retry = retry.increment(method='GET', response=response.raw)
            response.close()
            retry.sleep(response.raw)

    def _send_signed_get(self, url: str, params: Dict[str, Any]) -> requests.Response:
        response = self.session.get(
            url, headers={
                'X-MBX-APIKEY': self.api_key,
                _SIGNED_GET_TRANSPORT_HEADER: _SIGNED_GET_TRANSPORT_VALUE,
            }, params=params, timeout=SYNC_HTTP_TIMEOUT, allow_redirects=False, stream=True,
        )
        if 300 <= response.status_code < 400:
            response.close()
            raise ExchangeException('Signed GET redirect rejected')
        return response

    @staticmethod
    def _is_position_clock_rejection(url: str, response: requests.Response) -> bool:
        position_url = BinanceAuxiliary.perp_url.value + BinanceAuxiliary.url_perp_position_risk.value
        if url != position_url or response.status_code != 400:
            return False
        try:
            body = response.json()
        except ValueError:
            return False
        code = body.get('code') if isinstance(body, dict) else None
        return type(code) is int and code == -1021

    def _recover_position_query_clock(
        self, url: str, params: Dict[str, Any], rejected: requests.Response,
    ) -> Tuple[requests.Response, Optional[int]]:
        started = time.monotonic_ns()
        try:
            with self.session.get(
                BinanceAuxiliary.perp_url.value + '/fapi/v1/time',
                headers={'X-MBX-APIKEY': None, _SIGNED_GET_TRANSPORT_HEADER: _SIGNED_GET_TRANSPORT_VALUE},
                timeout=_POSITION_CLOCK_TIMEOUT, allow_redirects=False, stream=True,
            ) as clock:
                if clock.status_code != 200:
                    return rejected, None
                sample = clock.json()
        except (requests.exceptions.RequestException, ValueError):
            return rejected, None

        rtt_ns = time.monotonic_ns() - started
        server_ms = sample.get('serverTime') if isinstance(sample, dict) else None
        if type(server_ms) is not int or not 10**12 <= server_ms < 10**13 or rtt_ns > _POSITION_CLOCK_MAX_RTT_NS:
            return rejected, None
        self.logger.warning(
            'BN positionRisk retry after -1021: clock_rtt_ms=%d server_minus_local_ms=%d retry_id=%d',
            rtt_ns // 1_000_000, server_ms - self.get_timestamp(), started,
        )
        # The server sample is from within the bounded round trip. Using it
        # directly avoids advancing the signed timestamp based on local skew.
        retry_params = {name: value for name, value in params.items() if name != 'signature'}
        try:
            self._sign_parameters(retry_params, server_ms)
            response = self._consume_signed_get_response(self._send_signed_get(url, retry_params))
        except Exception:
            self._log_position_clock_result(started, 'no_reply', None)
            raise
        return response, started

    def _log_position_clock_result(self, retry_id: int, outcome: str, status: Optional[int]) -> None:
        try:
            self.logger.warning(
                'BN positionRisk retry result: retry_id=%d outcome=%s http_status=%s', retry_id, outcome, status,
            )
        except Exception:
            # This diagnostic must not replace the original response or failure.
            pass

    @staticmethod
    def _consume_signed_get_response(response: requests.Response) -> requests.Response:
        try:
            # Final body failures must escape the application retry loop.
            _ = response.content
            return response
        finally:
            response.close()

    @async_retry_decorator(max_retries=RETRY_TIMES, wait_time=RETRY_INTERVAL)
    async def async_request(self, method, url, use_sign=True, http_client=None, params=None):
        return await self.async_request_once(
            method,
            url,
            use_sign=use_sign,
            http_client=http_client,
            params=params,
        )

    async def async_request_once(
        self,
        method,
        url,
        use_sign=True,
        http_client=None,
        params=None,
    ):
        """Send one HTTP attempt without transport-level replay.

        Order POST callers use this path because a lost response does not prove
        that Binance rejected the order. Replaying a MARKET POST can create a
        second fill; the caller must reconcile the original client order ID.
        """
        try:
            headers = {}
            if use_sign:
                headers.update({'X-MBX-APIKEY': self.api_key})
            if http_client:
                resp = await self.requests_result(method, url, headers, http_client, params=params)
            else:
                async with httpx.AsyncClient() as client:
                    resp = await self.requests_result(method, url, headers, client, params=params)
            if resp.status_code in [418, 429]:
                retry_after = int(resp.headers['Retry-After'])
                self.logger.info(f'Request failed {resp.content} sleep:{retry_after}')
                await asyncio.sleep(retry_after)
            result = resp.json()
            if 'code' in result:
                if result['code'] == -1013:
                    # BN -1013 is a generic "Filter failure" covering several sub-types
                    # (LOT_SIZE / MIN_NOTIONAL / PRICE_FILTER / ...); the specific one
                    # is in `msg`. Blindly mapping all to MinNotionalException misled
                    # callers (e.g. LOT_SIZE step misalignment retried as min-notional).
                    msg = result.get('msg') or ''
                    upper = msg.upper()
                    if 'NOTIONAL' in upper:
                        return None, MinNotionalException.__name__
                    if 'LOT_SIZE' in upper:
                        return None, LotSizeException.__name__
                    # other -1013 filter failures: surface the raw msg instead of
                    # mislabeling, so the actual filter is visible to the caller.
                    self.logger.debug(f'BN -1013 filter failure (unclassified): {msg}')
                    return None, f'BN -1013 filter failure: {msg}' if msg else 'BN -1013 filter failure'
                if result['code'] == -2010:
                    # -2010 is a generic NEW_ORDER_REJECTED code.  Only the
                    # explicit balance message is safe to classify as a
                    # confirmed rejection.  "Duplicate order sent" can mean a
                    # prior POST with this client ID succeeded and its response
                    # was lost; callers must reconcile that ID rather than
                    # retrying the MARKET order.
                    msg = str(result.get('msg') or '')
                    upper = msg.upper()
                    if 'INSUFFICIENT' in upper and 'BALANCE' in upper:
                        return None, InsufficientBalanceException.__name__
                    return None, f'BN -2010 order rejected: {msg}'
            if resp.status_code != 200:
                return None, f'http err:{resp.status_code} result:{resp.content}'
            return result, None
        except Exception as e:
            self.logger.exception(e)
            raise ExchangeException(f'request error {method} {url}') from e

    async def requests_result(self, method, url, headers, client, params=None):
        # httpx versions differ on space encoding (+ versus %20). Preserve the
        # same form encoding used by the signer and synchronous requests path.
        if params:
            request_url = httpx.URL(url)
            query = urlencode(params, doseq=True).encode('ascii')
            query = b'&'.join(filter(None, (request_url.query, query)))
            url = request_url.copy_with(query=query)
        if method == 'GET':
            resp = await client.get(url, headers=headers, timeout=5)
        elif method == 'POST':
            resp = await client.post(url, headers=headers, timeout=5)
        elif method == 'DELETE':
            resp = await client.delete(url, headers=headers, timeout=5)
        else:
            return None
        return resp

    @staticmethod
    def get_timestamp():
        return time_handler.get_timestamp_ms()

    def _hashing(self, query_string):
        """
        使用 Ed25519 私钥签名（代替 HMAC-SHA256）
        返回 Base64 编码的签名字符串
        """
        try:
            # 私钥以 Base64 存储
            private_key_bytes = base64.b64decode(self.secret_key)
            signing_key = SigningKey(private_key_bytes)

            signed = signing_key.sign(query_string.encode("UTF-8")).signature
            signature_b64 = base64.b64encode(signed).decode("ASCII")
            return signature_b64
        except Exception as e:
            self.logger.exception(e)
            raise ExchangeException("Ed25519 签名失败") from e

    def _make_public_url(self, url_path, params):
        query_string = urlencode(params, True)
        url = self._url + url_path
        if query_string:
            url = url + '?' + query_string
        return url

    @staticmethod
    def _make_usdm_public_url(url_path: str, params: Dict[str, Any]) -> str:
        """Build a USD-M public URL independently of the client account mode."""
        query_string = urlencode(params, True)
        url = BinanceAuxiliary.perp_url.value + url_path
        if query_string:
            url = url + '?' + query_string
        return url

    def _sign_parameters(
        self, params: Dict[str, Any], timestamp: int,
    ) -> Dict[str, Any]:
        # Preserve the original builder's in-place first-sign byte encoding.
        params.setdefault('recvWindow', RECVWINDOW)
        params['timestamp'] = timestamp
        payload = urlencode(params, doseq=True)
        params['signature'] = self._hashing(payload)
        return params

    def _make_private_url(self, url_path, params, use_sign=True, timestamp=True):
        timestamp1 = self.get_timestamp()
        if use_sign:
            self._sign_parameters(params, timestamp1)
        else:
            params['timestamp'] = timestamp1
        url = f"{self._url}{url_path}"
        return url, params, timestamp1

    def get_exchange_information(self):
        url, params, _ = self._make_private_url(url_path=BinanceAuxiliary.url_exchange.value,
                                                params={}, use_sign=False, timestamp=False)
        exch_info = self.request(HttpMmthod.GET.name, url, use_sign=False)
        return exch_info

    def get_alpha_exchange_information(self):
        url, params, _ = self._make_private_url(url_path=BinanceAuxiliary.url_alpha_exchange_info.value,
                                                params={}, use_sign=False, timestamp=False)
        exch_info = self.request(HttpMmthod.GET.name, url, use_sign=False)
        return exch_info

    def get_account_information(self):
        url, params, _ = self._make_private_url(url_path=BinanceAuxiliary.url_balance.value,
                                                params={})
        account = self.request(HttpMmthod.GET.name, url, params=params)
        return account

    def get_account_trade_list(self, symbol, start_time=None, end_time=None):
        params = {'symbol': symbol}
        if start_time:
            params['startTime'] = start_time
        if end_time:
            params['endTime'] = end_time
        url, params, _ = self._make_private_url(url_path=BinanceAuxiliary.url_trade.value,
                                                params=params)
        trade_list = self.request(HttpMmthod.GET.name, url, params=params)
        return trade_list

    def get_account_all_orders(self, symbol):
        url, params, _ = self._make_private_url(url_path=BinanceAuxiliary.url_all_order.value,
                                                params={RestfulRequestsAttribute.symbol: symbol})

        all_orders = self.request(HttpMmthod.GET.name, url, params=params)
        return all_orders

    def get_account_open_orders(self, symbol=None):
        params = {}
        if symbol:
            params['symbol'] = symbol
        url, params, _ = self._make_private_url(url_path=BinanceAuxiliary.url_open_order.value,
                                                params=params)

        open_orders = self.request(HttpMmthod.GET.name, url, params=params)
        return open_orders

    def get_ticker_24hr(self, symbol=None):
        params = {}
        if symbol is not None:
            params[RestfulRequestsAttribute.symbol.name] = symbol.upper()
        url = self._make_public_url(url_path=BinanceAuxiliary.url_ticker_24hr.value,
                                    params=params)
        price = self.request(HttpMmthod.GET.name, url, use_sign=False)
        return price

    def get_perp_ticker_24hr(self, symbol=None):
        params = {}
        if symbol is not None:
            params[RestfulRequestsAttribute.symbol.name] = symbol.upper()
        url = self._make_public_url(url_path=BinanceAuxiliary.url_perp_ticker_24hr.value,
                                    params=params)
        stats = self.request(HttpMmthod.GET.name, url, use_sign=False)
        return stats

    def get_usdm_exchange_information(self) -> Any:
        """Return all Binance USD-M instruments, including dated futures.

        The existing ``get_exchange_information`` method is the spot endpoint
        even when the client uses the fapi base URL. Keep this explicit method
        separate so callers cannot silently hit ``/api/v3`` on fapi.
        """
        url = self._make_usdm_public_url(
            url_path=BinanceAuxiliary.url_usdm_exchange.value,
            params={},
        )
        return self.request(HttpMmthod.GET.name, url, use_sign=False)

    def get_usdm_orderbook(
            self,
            symbol: str,
            limit: Optional[int] = None,
    ) -> Any:
        """Return a Binance USD-M L2 snapshot for perpetual or dated futures."""
        params = {RestfulRequestsAttribute.symbol.name: symbol}
        if limit is not None:
            params[RestfulRequestsAttribute.limit.name] = limit
        url = self._make_usdm_public_url(
            url_path=BinanceAuxiliary.url_usdm_orderbook.value,
            params=params,
        )
        return self.request(HttpMmthod.GET.name, url, use_sign=False)

    def get_orderbook(self, symbol, limit=None):
        params = {RestfulRequestsAttribute.symbol.name: symbol}
        if limit is not None:
            params[RestfulRequestsAttribute.limit.name] = limit
        url = self._make_public_url(url_path=BinanceAuxiliary.url_orderbook.value,
                                    params=params)
        ob = self.request(HttpMmthod.GET.name, url, use_sign=False)
        return ob

    def get_klines(self, symbol, interval, from_date=None, to_date=None):
        params = {RestfulRequestsAttribute.symbol.name: symbol,
                  RestfulRequestsAttribute.interval.name: interval}
        if from_date:
            params[RestfulRequestsAttribute.startTime.name] = from_date * 1000
        if to_date:
            params[RestfulRequestsAttribute.endTime.name] = to_date * 1000
        # Query params are already encoded into the URL by _make_public_url;
        # passing them again makes requests duplicate them and spot /api/v3
        # rejects with -1101 "Duplicate values for parameter".
        url = self._make_public_url(url_path=BinanceAuxiliary.url_kline.value,
                                    params=params)
        datas = self.request(HttpMmthod.GET.name, url, use_sign=False)
        return datas

    def get_balances(self):
        params = {}
        url, params, _ = self._make_private_url(url_path=BinanceAuxiliary.url_balance.value,
                                                params=params)
        balances = self.request(HttpMmthod.GET.name, url, params=params)
        return balances

    def get_nonzero_spot_balances(self) -> list:
        """Return spot balance dicts where free + locked > 0."""
        resp = self.get_balances()
        balances = resp.get('balances', []) if isinstance(resp, dict) else resp or []
        return [
            b for b in balances
            if Decimal(str(b.get('free') or 0)) + Decimal(str(b.get('locked') or 0)) > 0
        ]

    def get_wallet(self, quoteasset):
        params = {BinanceRestful.balance_wallet_quote_asset.value: quoteasset}
        url, params, _ = self._make_private_url(url_path=BinanceAuxiliary.url_wallet.value,
                                                params=params)
        balances = self.request(HttpMmthod.GET.name, url, params=params)
        return balances

    def get_deposit_history(self, start_time=None, end_time=None, offset=None, limit=10):
        """Capital history; fixed inclusive window and explicit offset pagination."""
        params = {'limit': limit}
        params.update({key: value for key, value in (
            ('startTime', start_time), ('endTime', end_time), ('offset', offset)
        ) if value is not None})
        url, params, _ = self._make_private_url(
            url_path=BinanceAuxiliary.url_deposit_history.value, params=params)
        return self.request(HttpMmthod.GET.name, url, params=params)

    def get_withdraw_history(self, start_time=None, end_time=None, offset=None, limit=10):
        """Capital history; fixed inclusive window and explicit offset pagination."""
        params = {'limit': limit}
        params.update({key: value for key, value in (
            ('startTime', start_time), ('endTime', end_time), ('offset', offset)
        ) if value is not None})
        url, params, _ = self._make_private_url(
            url_path=BinanceAuxiliary.url_withdraw_history.value, params=params)
        return self.request(HttpMmthod.GET.name, url, params=params)

    def _get_account_history(self, path, params):
        url, params, _ = self._make_private_url(url_path=path, params=params)
        return self.request(HttpMmthod.GET.name, url, params=params)

    def get_wallet_universal_transfer_history(self, transfer_type, **page):
        """GET wallet universal transfer history; never replaces legacy history."""
        params = {'type': transfer_type, 'current': page.get('current', 1),
                  'size': page.get('size', 100)}
        params.update({key: page[name] for key, name in (
            ('startTime', 'start_time'), ('endTime', 'end_time')) if name in page})
        return self._get_account_history('/sapi/v1/asset/transfer', params)

    def get_subaccount_transfer_history(self, direction, **window):
        """Sub-account's own transfer history. Saturation needs time splitting."""
        if direction not in (1, 2):
            raise ValueError('Explicit incoming/outgoing direction is required')
        params = {'type': direction, 'limit': window.get('limit', 100)}
        params.update({key: window[name] for key, name in (
            ('startTime', 'start_time'), ('endTime', 'end_time')) if name in window})
        return self._get_account_history('/sapi/v1/sub-account/transfer/subUserHistory', params)

    def get_master_universal_transfer_history(self, **page):
        """Master history for an explicitly verified sub-account scope."""
        params = {'page': page.get('page', 1), 'limit': page.get('limit', 100)}
        params.update({key: page[name] for key, name in (
            ('startTime', 'start_time'), ('endTime', 'end_time'),
            ('fromEmail', 'from_email'), ('toEmail', 'to_email')) if name in page})
        return self._get_account_history('/sapi/v1/sub-account/universalTransfer', params)

    def get_master_spot_transfer_history(self, **page):
        params = {'limit': page.get('limit', 100)}
        params.update({key: page[name] for key, name in (
            ('startTime', 'start_time'), ('endTime', 'end_time'),
            ('fromEmail', 'from_email'), ('toEmail', 'to_email')) if name in page})
        return self._get_account_history('/sapi/v1/sub-account/sub/transfer/history', params)

    def get_transfer_history(self):
        url, params, _ = self._make_private_url(url_path=BinanceAuxiliary.url_transfer_history.value,
                                                params={
                                                    'limit': 10
                                                })
        try:
            datas = self.request(HttpMmthod.GET.name, url, params=params)
        except:
            return []
        return datas

    def get_transfer_history_sub(self):
        url_in, params, _ = self._make_private_url(url_path=BinanceAuxiliary.url_transfer_sub_history.value,
                                                   params={
                                                       'type': 1,
                                                       'limit': 10
                                                   })
        data_in = self.request(HttpMmthod.GET.name, url_in, params=params)
        url_out, params, _ = self._make_private_url(url_path=BinanceAuxiliary.url_transfer_sub_history.value,
                                                    params={
                                                        'type': 2,
                                                        'limit': 10
                                                    })
        data_out = self.request(HttpMmthod.GET.name, url_out, params=params)
        datas = data_in + data_out
        return datas

    def universal_transfer(self, transfer_type: str, asset: str, amount: str) -> dict:
        """Transfer assets between account types (e.g. MAIN_UMFUTURE, UMFUTURE_MAIN)."""
        params = {'type': transfer_type, 'asset': asset, 'amount': amount}
        url, params, _ = self._make_private_url(
            url_path=BinanceAuxiliary.url_universal_transfer.value, params=params
        )
        return self.request(HttpMmthod.POST.name, url, params=params)

    def futures_transfer(self, asset: str, amount: str, direction: str = '2') -> dict:
        """Transfer via /sapi/v1/futures/transfer. direction='1' spot->futures, '2' futures->spot."""
        params = {'asset': asset, 'amount': amount, 'type': direction}
        url, params, _ = self._make_private_url(
            url_path=BinanceAuxiliary.url_futures_transfer.value, params=params
        )
        return self.request(HttpMmthod.POST.name, url, params=params)

    def fapi_transfer(self, asset: str, amount: str, direction: str = 'OUT') -> dict:
        """Transfer via /fapi/v1/transfer fapi endpoint. direction='OUT' withdraws from futures."""
        params = {'asset': asset, 'amount': amount, 'collateralAmount': amount, 'direction': direction}
        url, params, _ = self._make_private_url(
            url_path=BinanceAuxiliary.url_fapi_transfer.value, params=params
        )
        return self.request(HttpMmthod.POST.name, url, params=params)

    def get_perp_funding_rate(self, symbol=None, start_time=None, end_time=None, limit=1000):
        params = {}
        if symbol:
            params['symbol'] = symbol
        if start_time:
            params['startTime'] = start_time
        if end_time:
            params['endTime'] = end_time
        if limit:
            params['limit'] = limit
        url, params, _ = self._make_private_url(url_path=BinanceAuxiliary.url_perp_funding_rate.value,
                                                params=params, use_sign=False)
        # _make_private_url does NOT embed the query in the URL — dropping
        # params here silently ignored symbol/limit/startTime and the API
        # returned the global latest-100 rows for every request.
        datas = self.request(HttpMmthod.GET.name, url, params=params, use_sign=False)
        return datas

    def get_perp_last_funding_rate(self, symbol=None):
        params = {}
        if symbol:
            params['symbol'] = symbol
        url, params, _ = self._make_private_url(url_path=BinanceAuxiliary.url_perp_last_funding_rate.value,
                                                params=params, use_sign=False)
        datas = self.request(HttpMmthod.GET.name, url, params=params, use_sign=False)
        return datas

    def get_perp_last_funding_rate_info(self):
        params = {}
        url, params, _ = self._make_private_url(url_path=BinanceAuxiliary.url_perp_last_funding_rate_info.value,
                                                params=params, use_sign=False)
        datas = self.request(HttpMmthod.GET.name, url, use_sign=False)
        return datas

    def get_perp_ticker_price(self, symbol=None):
        params = {}
        if symbol:
            params['symbol'] = symbol
        url, params, _ = self._make_private_url(url_path=BinanceAuxiliary.url_perp_ticker_price.value,
                                                params=params, use_sign=False)
        datas = self.request(HttpMmthod.GET.name, url, params=params, use_sign=False)
        return datas

    def get_perp_open_interes_hist(self, symbol, period, limit=None, start_time=None, end_time=None):
        params = {}
        params['symbol'] = symbol
        params['period'] = period
        if limit:
            params['limit'] = limit
        if start_time:
            params['startTime'] = start_time
        if end_time:
            params['endTime'] = end_time

        url, params, _ = self._make_private_url(url_path=BinanceAuxiliary.url_perp_open_interes_hist.value,
                                                params=params)
        datas = self.request(HttpMmthod.GET.name, url, params=params)
        return datas

    def get_perp_all_order(self, symbol, limit=None, start_time=None, end_time=None):
        params = {}
        params['symbol'] = symbol
        if limit:
            params['limit'] = limit
        if start_time:
            params['startTime'] = start_time
        if end_time:
            params['endTime'] = end_time

        url, params, _ = self._make_private_url(url_path=BinanceAuxiliary.url_perp_all_order.value,
                                                params=params)
        datas = self.request(HttpMmthod.GET.name, url, params=params)
        return datas

    def get_perp_open_orders(self, symbol=None):
        """Return currently open USD-M futures orders, optionally by symbol."""
        params = {}
        if symbol:
            params['symbol'] = symbol
        url, params, _ = self._make_private_url(
            url_path=BinanceAuxiliary.url_perp_open_order.value,
            params=params,
        )
        return self.request(HttpMmthod.GET.name, url, params=params)

    def get_perp_klines(self, symbol, interval, start_time=None, end_time=None, limit=None):
        """Public perp klines (/fapi/v1/klines). Times are epoch milliseconds.

        Same payload shape as spot get_klines: list of
        [openTime, open, high, low, close, volume, closeTime, ...].
        """
        params = {RestfulRequestsAttribute.symbol.name: symbol,
                  RestfulRequestsAttribute.interval.name: interval}
        if start_time:
            params[RestfulRequestsAttribute.startTime.name] = start_time
        if end_time:
            params[RestfulRequestsAttribute.endTime.name] = end_time
        if limit:
            params['limit'] = limit
        url = self._make_public_url(url_path=BinanceAuxiliary.url_perp_kline.value,
                                    params=params)
        datas = self.request(HttpMmthod.GET.name, url, use_sign=False)
        return datas

    def get_perp_user_trades(self, symbol, order_id=None, start_time=None, end_time=None, limit=None, from_id=None):
        """Account trade list (/fapi/v1/userTrades): per-fill records including
        `commission` / `commissionAsset`, which allOrders does not return."""
        params = {}
        params['symbol'] = symbol
        if from_id is not None:
            params['fromId'] = from_id
        if order_id:
            params['orderId'] = order_id
        if limit:
            params['limit'] = limit
        if start_time:
            params['startTime'] = start_time
        if end_time:
            params['endTime'] = end_time

        url, params, _ = self._make_private_url(url_path=BinanceAuxiliary.url_perp_user_trades.value,
                                                params=params)
        datas = self.request(HttpMmthod.GET.name, url, params=params)
        return datas

    def get_perp_force_order(self, symbol, limit=None, start_time=None, end_time=None):
        params = {}
        params['symbol'] = symbol
        if limit:
            params['limit'] = limit
        if start_time:
            params['startTime'] = start_time
        if end_time:
            params['endTime'] = end_time

        url, params, _ = self._make_private_url(url_path=BinanceAuxiliary.url_perp_force_order.value,
                                                params=params)
        datas = self.request(HttpMmthod.GET.name, url, params=params)
        return datas

    def get_perp_position_risk(self, symbol=None):
        params = {}
        if symbol:
            params['symbol'] = symbol
        url, params, _ = self._make_private_url(url_path=BinanceAuxiliary.url_perp_position_risk.value,
                                                params=params)
        datas = self.request(HttpMmthod.GET.name, url, params=params)
        return datas

    def get_perp_income(self, symbol=None, start_time=None, end_time=None, income_type='FUNDING_FEE', page=None, limit=None):
        params = {}
        if symbol:
            params['symbol'] = symbol
        if start_time:
            params['startTime'] = start_time
        if end_time:
            params['endTime'] = end_time
        params['incomeType'] = income_type
        if page is not None:
            params['page'] = page
        if limit is not None:
            params['limit'] = limit
        url, params, _ = self._make_private_url(url_path=BinanceAuxiliary.url_perp_income.value,
                                                params=params)
        datas = self.request(HttpMmthod.GET.name, url, params=params)
        return datas

    def get_perp_balance(self):
        params = {}
        url, params, _ = self._make_private_url(url_path=BinanceAuxiliary.url_perp_balance.value,
                                                params=params)
        datas = self.request(HttpMmthod.GET.name, url, params=params)
        return datas

    def get_nonzero_perp_balances(self) -> list:
        """Return perp account balance dicts where balance != 0."""
        result = self.get_perp_balance()
        items = result if isinstance(result, list) else []
        return [b for b in items if Decimal(str(b.get('balance') or 0)) != 0]

    def get_active_perp_positions(self) -> list:
        """Return open perp position dicts where positionAmt != 0."""
        result = self.get_perp_position_risk()
        items = result if isinstance(result, list) else ([result] if result else [])
        return [p for p in items if Decimal(str(p.get('positionAmt') or 0)) != 0]

    def get_perp_account(self):
        params = {}
        url, params, _ = self._make_private_url(url_path=BinanceAuxiliary.url_perp_account.value,
                                                params=params)
        datas = self.request(HttpMmthod.GET.name, url, params=params)
        return datas

    def get_perp_multi_margin(self):
        params = {}
        url, params, _ = self._make_private_url(url_path=BinanceAuxiliary.url_perp_multi_margin.value,
                                                params=params)
        datas = self.request(HttpMmthod.GET.name, url, params=params)
        return datas

    def update_perp_margin_type(self, symbol, margin_type):
        params = {'symbol': symbol, 'marginType': margin_type}
        url, params, _ = self._make_private_url(url_path=BinanceAuxiliary.url_perp_margin_type.value,
                                                params=params)
        datas = self.request(HttpMmthod.GET.name, url, params=params)
        return datas

    async def place_market_order(self, symbol, client_order_id, side, volume, http_client=None):
        params = {'symbol': symbol, 'side': side, 'type': 'MARKET',
                  'quantity': volume, 'newClientOrderId': client_order_id,
                  'selfTradePreventionMode': 'EXPIRE_MAKER', 'newOrderRespType': 'FULL'}

        url, params, timestamp = self._make_private_url(url_path=BinanceAuxiliary.url_order.value,
                                                        params=params)
        datas, err = await self.async_request_once(
            HttpMmthod.POST.name,
            url,
            http_client=http_client,
            params=params,
        )
        return datas, err, timestamp

    def get_spot_order(self, symbol, order_id=None, client_order_id=None):
        """Return one spot order by Binance order ID or client order ID."""
        if not order_id and not client_order_id:
            raise ValueError("order_id or client_order_id is required")

        params = {'symbol': symbol}
        if order_id:
            params['orderId'] = order_id
        if client_order_id:
            params['origClientOrderId'] = client_order_id
        url, params, _ = self._make_private_url(
            url_path=BinanceAuxiliary.url_order.value,
            params=params,
        )
        return self.request(HttpMmthod.GET.name, url, params=params)

    async def place_maker_order(self, symbol, client_order_id, side, volume, price, http_client=None):
        params = {'symbol': symbol, 'side': side, 'type': 'LIMIT_MAKER', 'price': price,
                  'quantity': volume, 'newClientOrderId': client_order_id, 'selfTradePreventionMode': 'EXPIRE_MAKER'}

        url, params, timestamp = self._make_private_url(url_path=BinanceAuxiliary.url_order.value,
                                                        params=params)
        datas, err = await self.async_request(HttpMmthod.POST.name, url, http_client=http_client, params=params)
        return datas, err, timestamp

    async def place_limit_order(self, symbol, client_order_id, side, volume, price, http_client=None):
        params = {'symbol': symbol, 'side': side, 'type': 'LIMIT', 'price': price, 'timeInForce': 'GTC',
                  'quantity': volume, 'newClientOrderId': client_order_id, 'selfTradePreventionMode': 'EXPIRE_TAKER'}

        url, params, timestamp = self._make_private_url(url_path=BinanceAuxiliary.url_order.value,
                                                        params=params)
        datas, err = await self.async_request(HttpMmthod.POST.name, url, http_client=http_client, params=params)
        return datas, err, timestamp

    def get_trade(self, symbol, order_id=None, start_time=None, end_time=None, from_id=None):
        params = {'symbol': symbol, 'limit': BinanceAuxiliary.url_limit.value}
        if order_id:
            params['orderId'] = order_id
        if from_id:
            params['fromId'] = from_id
        else:
            if start_time:
                params['startTime'] = start_time
            if end_time:
                params['endTime'] = end_time
        url, params, _ = self._make_private_url(url_path=BinanceAuxiliary.url_trade.value,
                                                params=params)
        datas = self.request(HttpMmthod.GET.name, url, params=params)
        return datas

    def get_order(self, symbol, order_id=None, start_time=None, end_time=None):
        params = {'symbol': symbol, 'limit': BinanceAuxiliary.url_limit.value}
        if order_id:
            params['orderId'] = order_id
        else:
            if start_time:
                params['startTime'] = start_time
            if end_time:
                params['endTime'] = end_time

        url, params, _ = self._make_private_url(url_path=BinanceAuxiliary.url_all_order.value,
                                                params=params)
        datas = self.request(HttpMmthod.GET.name, url, params=params)
        return datas

    async def cancel_order(self, symbol, order_id=None, client_order_id=None, http_client=None):
        params = {'symbol': symbol}
        if order_id:
            params['orderId'] = order_id
        if client_order_id:
            params['origClientOrderId'] = client_order_id
        url, params, timestamp = self._make_private_url(url_path=self._cancel_order_path(),
                                                        params=params)
        # http_client must be passed by keyword: positionally it lands in
        # use_sign, dropping the X-MBX-APIKEY header (-2014 on every cancel).
        datas, err = await self.async_request(HttpMmthod.DELETE.name, url,
                                              http_client=http_client, params=params)
        return datas, err, timestamp

    @staticmethod
    def _cancel_order_path():
        return BinanceAuxiliary.url_order.value

    def restful_place_market_order(self, symbol, client_order_id, side, volume):
        params = {'symbol': symbol, 'side': side, 'type': 'MARKET',
                  'quantity': volume, 'newClientOrderId': client_order_id, 'selfTradePreventionMode': 'EXPIRE_MAKER'}

        url, params, timestamp = self._make_private_url(url_path=BinanceAuxiliary.url_order.value,
                                                        params=params)
        datas = self.request(HttpMmthod.POST.name, url, params=params)
        return datas, timestamp

    def cancel_symbol_all_order(self, symbol):
        params = {'symbol': symbol}
        url, params, _ = self._make_private_url(url_path=BinanceAuxiliary.url_cancel_all_order.value,
                                                params=params)
        datas = self.request(HttpMmthod.DELETE.name, url)
        return datas

    def restful_place_limit_order(self, symbol, client_order_id, side, volume, price):
        params = {'symbol': symbol, 'side': side, 'type': 'LIMIT', 'price': price, 'timeInForce': 'GTC',
                  'quantity': volume, 'newClientOrderId': client_order_id, 'selfTradePreventionMode': 'EXPIRE_TAKER'}

        url, params, timestamp = self._make_private_url(url_path=BinanceAuxiliary.url_order.value,
                                                        params=params)
        datas = self.request(HttpMmthod.POST.name, url, params=params)
        return datas, timestamp

    def get_funding_balance(self):
        params = {}
        url, params, _ = self._make_private_url(url_path=BinanceAuxiliary.url_funding_balance.value,
                                                params=params)
        balances = self.request(HttpMmthod.POST.name, url, params=params)
        return balances

    def get_alpha_balance(self):
        params = {}
        url, params, _ = self._make_private_url(url_path=BinanceAuxiliary.url_alpha_balance.value,
                                                params=params)
        balances = self.request(HttpMmthod.GET.name, url, params=params)
        return balances

    def get_alpha_coin(self):
        params = {}
        url, params, _ = self._make_private_url(url_path=BinanceAuxiliary.url_alpha_coin.value,
                                                params=params)
        balances = self.request(HttpMmthod.GET.name, url, params=params)
        return balances

    def get_commission_rate(self, symbol):
        """
        Get commission rate for a symbol.
        
        Args:
            symbol: Trading symbol (e.g., 'BTCUSDT')
        
        Returns:
            dict: {FeeStructureKey.maker.name: float, FeeStructureKey.taker.name: float} or None if failed
        """
        try:
            params = {'symbol': symbol}
            
            # Use different API endpoints for spot and futures
            if hasattr(self, '_url') and 'fapi' in self._url:
                # Futures API: /fapi/v1/commissionRate
                url, params, _ = self._make_private_url(
                    url_path=BinanceAuxiliary.url_commission_rate.value,
                    params=params
                )
                result = self.request(HttpMmthod.GET.name, url, params=params)
                
                if result and isinstance(result, dict):
                    maker_rate = float(result.get('makerCommissionRate', 0))
                    taker_rate = float(result.get('takerCommissionRate', 0))
                    return {FeeStructureKey.maker.name: maker_rate, FeeStructureKey.taker.name: taker_rate}
            else:
                # Spot API: /api/v3/account/commission
                url, params, _ = self._make_private_url(
                    url_path=BinanceAuxiliary.url_spot_commission_rate.value,
                    params=params
                )
                result = self.request(HttpMmthod.GET.name, url, params=params)
                
                if result and isinstance(result, dict):
                    # Spot API returns standardCommission with maker/taker rates
                    standard_commission = result.get('standardCommission', {})
                    if standard_commission:
                        maker_rate = float(standard_commission.get('maker', 0))
                        taker_rate = float(standard_commission.get('taker', 0))
                        return {FeeStructureKey.maker.name: maker_rate, FeeStructureKey.taker.name: taker_rate}
            
            return None
        except Exception as e:
            market_type = InstCodeType.PERP.name if hasattr(self, '_url') and 'fapi' in self._url else InstCodeType.SPOT.name
            if self.logger:
                self.logger.info(f"Failed to get commission rate from Binance {market_type} for {symbol}: {e}")
            return None


class BinancePerpClient(BinanceClient):
    def __init__(self, logger, key=None, secret=None, passphrase=None, account_id=None):
        super().__init__(logger, key, secret, passphrase, account_id)
        self._url = BinanceAuxiliary.perp_url.value

    @staticmethod
    def _cancel_order_path():
        # Inherited cancel_order previously hit the spot path (/api/v3/order)
        # against the fapi base URL — every perp cancel was doomed.
        return BinanceAuxiliary.url_perp_order.value

    def set_leverage(self, symbol, leverage):
        """
        设置合约杠杆倍数
        API: POST /fapi/v1/leverage
        
        Args:
            symbol: 交易对，如 'BTCUSDT'
            leverage: 杠杆倍数，1-125
            
        Returns:
            响应数据
        """
        params = {'symbol': symbol, 'leverage': leverage}
        url, params, _ = self._make_private_url(
            url_path=BinanceAuxiliary.url_perp_leverage.value,
            params=params
        )
        result = self.request(HttpMmthod.POST.name, url, params=params)
        return result

    def set_margin_type(self, symbol, margin_type='ISOLATED'):
        """
        设置合约保证金模式
        API: POST /fapi/v1/marginType
        
        Args:
            symbol: 交易对，如 'BTCUSDT'
            margin_type: 'ISOLATED' 或 'CROSSED'，默认 'ISOLATED'
            
        Returns:
            响应数据
        """
        params = {'symbol': symbol, 'marginType': margin_type}
        url, params, _ = self._make_private_url(
            url_path=BinanceAuxiliary.url_perp_margin_type.value,
            params=params
        )
        result = self.request(HttpMmthod.POST.name, url, params=params)
        return result

    async def place_perp_maker_order(self, symbol, client_order_id, side, volume, price, http_client=None):
        """
        合约maker限价单（Post-only）
        API: POST /fapi/v1/order
        
        Args:
            symbol: 交易对，如 'BTCUSDT'
            client_order_id: 客户端订单ID
            side: 'BUY' 或 'SELL'
            volume: 数量（币）
            price: 限价价格
            http_client: HTTP客户端（可选）
            
        Returns:
            (data, error, timestamp)
        """
        params = {
            'symbol': symbol,
            'side': side,
            'type': 'LIMIT',
            'price': price,
            'quantity': volume,
            'timeInForce': 'GTX',  # Post-only (Maker only)
            'newClientOrderId': client_order_id
        }
        url, params, timestamp = self._make_private_url(
            url_path=BinanceAuxiliary.url_perp_order.value,
            params=params
        )
        datas, err = await self.async_request(HttpMmthod.POST.name, url, http_client=http_client, params=params)
        return datas, err, timestamp

    async def place_perp_market_order(
        self,
        symbol,
        client_order_id,
        side,
        volume,
        http_client=None,
        reduce_only=False,
    ):
        """
        合约市价单（用于紧急平仓或快速开仓）
        API: POST /fapi/v1/order
        
        Args:
            symbol: 交易对，如 'BTCUSDT'
            client_order_id: 客户端订单ID
            side: 'BUY' 或 'SELL'
            volume: 数量（币）
            http_client: HTTP客户端（可选）
            reduce_only: 仅减仓；one-way mode 的平仓调用应设为 True
            
        Returns:
            (data, error, timestamp)
        """
        params = {
            'symbol': symbol,
            'side': side,
            'type': 'MARKET',
            'quantity': volume,
            'newClientOrderId': client_order_id,
            'newOrderRespType': 'RESULT'
        }
        if reduce_only:
            params['reduceOnly'] = 'true'
        url, params, timestamp = self._make_private_url(
            url_path=BinanceAuxiliary.url_perp_order.value,
            params=params
        )
        datas, err = await self.async_request_once(
            HttpMmthod.POST.name,
            url,
            http_client=http_client,
            params=params,
        )
        return datas, err, timestamp


class BinanceAlphaClient(BinanceClient):
    def __init__(self, logger, key=None, secret=None, passphrase=None, account_id=None):
        super().__init__(logger, key, secret, passphrase, account_id)
        self._url = BinanceAuxiliary.alpha_url.value
