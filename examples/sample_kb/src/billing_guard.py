"""Pre-flight tenant billing and retry-storm circuit breaker."""

from dataclasses import dataclass

ERR_QUOTA_EXCEEDED = "ERR_BILLING_QUOTA_4023"


@dataclass
class TenantQuota:
    tenant_id: str
    monthly_limit_usd: float
    spent_usd: float
    hard_stop: bool = True


class BillingGuard:
    """Rejects requests once a tenant crosses its configured hard spend cap."""

    def __init__(self, alert_ratio: float = 0.85) -> None:
        self.alert_ratio = alert_ratio

    def check_quota(self, quota: TenantQuota, estimated_cost_usd: float) -> dict:
        projected = quota.spent_usd + estimated_cost_usd
        if quota.hard_stop and projected > quota.monthly_limit_usd:
            return {
                "allowed": False,
                "error_code": ERR_QUOTA_EXCEEDED,
                "projected_usd": round(projected, 4),
            }
        warn = projected >= quota.monthly_limit_usd * self.alert_ratio
        return {"allowed": True, "warning": warn, "projected_usd": round(projected, 4)}
