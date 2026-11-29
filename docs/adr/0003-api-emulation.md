# ADR 0003: эмуляция Kubernetes API

Статус: принято.

## Решение
- `/version`: v1.34.x (kubectl допускает ±1 минор).
- Discovery: legacy и aggregated v2 из одного реестра ресурсов. В discovery только реально реализованные ресурсы.
- OpenAPI: `/openapi/v3` с лёгкими схемами, v2 заглушка.
- Watch: глобальный resourceVersion, кольцевой буфер событий с лимитом по байтам, 410 Gone при выходе за окно, bookmarks. Протокол JSON, protobuf не нужен.
- Table: `as=Table` для основных типов, запасной вариант Name/Age.
- metrics.k8s.io встроен в основной процесс, без aggregation layer.
- Auth этапа 1: TLS, client cert и static bearer, SelfSubjectAccessReview всегда allowed. ServiceAccount-токены и TokenReview на этапе 2, энфорсмент RBAC на этапе 4.
- Patch: strategic merge на этапе 2, упрощённый SSA, полный SSA на 3–4 этапах.
- CRD: этап 3–4. Prometheus Operator — non-goal.
- exec/port-forward: WebSocket v5 (SPDY только по необходимости для Lens).

Подробности и приоритеты: docs/research/b-api-subset.md.
