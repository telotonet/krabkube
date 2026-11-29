# ADR 0005: TLS и аутентификация API-сервера

Статус: принято.

## Решение
- Крейт `krab-tls`: rustls 0.23 (провайдер ring, tls12), tokio-rustls, rcgen (ring). Без openssl, aws-lc-rs, x509-parser и JWT-крейтов.
- PKI создаётся при первом старте в каталоге данных: CA (ECDSA P-256, 10 лет, не перегенерируется), серверный сертификат (1 год), клиентский `kubernetes-admin` / `system:masters` (1 год). Серверный и admin-сертификаты перевыпускаются при остатке менее 30 дней, серверный ещё и при смене списка SAN.
- TLS 1.2 и 1.3, ALPN `h2`, `http/1.1`. Клиентские сертификаты проверяются по CA, но необязательны: аноним проходит рукопожатие и получает `identity_from_peer == None`, дальше решает bearer-аутентификация.
- Bearer: статический файл токенов в формате `--token-auth-file` kube-apiserver (`token,user,uid,"group1,group2"`), в памяти хранятся только SHA-256 токенов, сравнение за постоянное время. Подписанные ServiceAccount-токены: JWT ES256, issuer `https://kubernetes.default.svc.cluster.local`, claims `kubernetes.io`.
- Порядок аутентификации в API: client cert, затем `Authorization: Bearer` (static, затем SA JWT), иначе anonymous / 401.

## Каталог данных (права каталога 0700)
| Файл | Права | Назначение |
|---|---|---|
| ca.crt, ca.key | 0644, 0600 | CA |
| server.crt, server.key | 0644, 0600 | сертификат API-сервера |
| admin.crt, admin.key | 0644, 0600 | клиент `kubernetes-admin` |
| pki.meta | 0644 | сроки и список SAN для решения о перевыпуске |
| sa.key | 0600 | PKCS#8 ключ подписи SA-токенов |

## Как подключить
В `krab-api/Cargo.toml` добавить `krab-tls = { path = "../krab-tls" }` и `tokio-rustls` не нужен отдельно (есть `krab_tls::tls::acceptor`).
```rust
let pki = krab_tls::pki::ensure(&data_dir, &hostname, &extra_sans)?;
let acceptor = krab_tls::tls::acceptor(&pki)?;
let signer = krab_tls::sa::Signer::new(&data_dir)?;
let tokens = krab_tls::tokens::StaticTokens::load(&token_file)?;
// в accept-цикле:
let tls = acceptor.accept(stream).await?;
let cert_identity = krab_tls::identity_from_peer(tls.get_ref().1);
// передать cert_identity в обработчик подключения (hyper serve_connection на tls)
// в authorized(): cert_identity.or_else(|| bearer.and_then(|t| tokens.authenticate(t).or_else(|| signer.verify(t).ok().map(|c| c.identity()))))
```
- `krab kubeconfig`: `krab_tls::kubeconfig::render(url, &pki, "krab")`, запись `krab_tls::kubeconfig::write(path, &text)` (права 0600).
- Выпуск токена: `krab_tls::tokens::generate()`; SA-токен: `signer.sign(ns, name, uid, &["aud"], ttl)`.
- Эндпоинты `/healthz`, `/livez`, `/readyz`, `/version` остаются без аутентификации, как сейчас.

## Ограничения
- Отзыва сертификатов (CRL) нет: ротация CA = удаление каталога PKI.
- SA-токен проверяется по подписи и сроку, существование ServiceAccount и привязка к поду не проверяются (TokenReview на этапе 2).
- Файл токенов читается один раз при старте.
