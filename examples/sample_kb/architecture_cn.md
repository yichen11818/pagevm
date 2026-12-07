---
title: 边缘网关虚拟内存与鉴权架构说明
version: 2.0
date: 2026-09-20
author: 基础架构组
status: active
tags: [架构, 网关, 限流, 鉴权]
---

# 边缘网关虚拟内存与鉴权架构说明

本文档对应英文规范 [rfc_002_auth_v2.md](rfc_002_auth_v2.md)，面向国内与出海多区域集群。

## 令牌校验与过期策略

自 v2.0 起，访问令牌有效期已从 24 小时收紧为 **15 分钟**（900 秒），签名算法统一升级为 **Ed25519**。
若客户端在令牌轮换后重放旧的刷新令牌，系统将在 500 毫秒内吊销整个 `family_id` 令牌家族，并返回 `ERR_REFRESH_REUSE_4019`。

## 多租户限流与熔断

网关入口采用令牌桶算法（详见 [rate_limiter.rs](src/rate_limiter.rs)）：
- 免费版租户默认突发容量 `120 req/min`；
- 企业版租户默认突发容量 `3000 req/min`；
- 超限统一返回 HTTP `429` 与错误码 `ERR_RATE_LIMIT_4291`，并附带 `Retry-After` 响应头。

## 计费保护

所有高成本推理请求在放行前必须经过 [billing_guard.py](src/billing_guard.py) 中的 `check_quota()` 校验，避免异常重试导致账单雪崩。
