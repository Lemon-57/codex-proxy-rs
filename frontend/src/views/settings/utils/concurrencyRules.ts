import type { AccountConcurrencyDefaults, ProviderAccountConcurrencyDefaults } from '@/api'
import type { BuiltinProvider } from '@/providers/catalog'
import { PROVIDER_IDS } from '@/providers/catalog'

export const MAX_CONCURRENCY_VALUE = 4_294_967_295

export interface ProviderPlanPreset {
  key: string
  label: string
}

export interface ProviderConcurrencyDraft {
  default: string
  plans: Record<string, string>
}

export type AccountConcurrencyRulesDraft = Record<string, ProviderConcurrencyDraft>

export const PROVIDER_PLAN_PRESETS: Record<BuiltinProvider, readonly ProviderPlanPreset[]> = {
  openai: [
    { key: 'free', label: 'Free' },
    { key: 'go', label: 'Go' },
    { key: 'plus', label: 'Plus' },
    { key: 'prolite', label: 'ProLite' },
    { key: 'pro', label: 'Pro' },
    { key: 'promax', label: 'ProMax' },
    { key: 'team', label: 'Business (team)' },
    { key: 'self_serve_business_prolite', label: 'Business Premium' },
    { key: 'enterprise', label: 'Enterprise' },
    { key: 'edu', label: 'Edu' },
    { key: 'edu_plus', label: 'Edu Plus' },
    { key: 'edu_pro', label: 'Edu Pro' },
  ],
  xai: [
    { key: 'free', label: 'Free' },
    { key: 'supergrok', label: 'SuperGrok' },
    { key: 'supergrokpro', label: 'SuperGrok Pro' },
    { key: 'supergrokheavy', label: 'SuperGrok Heavy' },
    { key: 'team', label: 'Team' },
    { key: 'enterprise', label: 'Enterprise' },
  ],
  antigravity: [
    { key: 'free-tier', label: 'Antigravity (Free)' },
    { key: 'standard-tier', label: 'Standard' },
    { key: 'g1-pro-tier', label: 'Google AI Pro' },
    { key: 'g1-ultra-tier', label: 'Google AI Ultra' },
  ],
}

export function isValidOptionalConcurrencyText(raw: string): boolean {
  const trimmed = raw.trim()
  if (!trimmed)
    return true
  if (!/^\d+$/.test(trimmed))
    return false
  const parsed = Number(trimmed)
  return Number.isSafeInteger(parsed) && parsed >= 0 && parsed <= MAX_CONCURRENCY_VALUE
}

function hasControlChar(value: string): boolean {
  for (let index = 0; index < value.length; index += 1) {
    const code = value.charCodeAt(index)
    if (code <= 0x1F || code === 0x7F)
      return true
  }
  return false
}

export function isValidPlanKey(raw: string): boolean {
  const key = raw.trim().toLowerCase()
  return Boolean(key)
    && key !== 'unknown'
    && key.length <= 128
    && !hasControlChar(key)
}

export function concurrencyRulesToDraft(
  rules?: AccountConcurrencyDefaults | null,
): AccountConcurrencyRulesDraft {
  const draft: AccountConcurrencyRulesDraft = {}
  for (const provider of PROVIDER_IDS) {
    draft[provider] = { default: '', plans: {} }
  }
  if (!rules)
    return draft
  for (const [rawProvider, entry] of Object.entries(rules)) {
    const provider = rawProvider.trim().toLowerCase()
    if (!provider || !entry)
      continue
    const plans: Record<string, string> = {}
    for (const [rawPlan, limit] of Object.entries(entry.plans ?? {})) {
      const plan = rawPlan.trim().toLowerCase()
      if (!plan || typeof limit !== 'number' || !Number.isFinite(limit))
        continue
      plans[plan] = String(limit)
    }
    draft[provider] = {
      default: typeof entry.default === 'number' && Number.isFinite(entry.default)
        ? String(entry.default)
        : '',
      plans,
    }
  }
  return draft
}

export function concurrencyRulesFromDraft(
  draft: AccountConcurrencyRulesDraft,
): AccountConcurrencyDefaults {
  const result: AccountConcurrencyDefaults = {}
  for (const [rawProvider, entry] of Object.entries(draft)) {
    const provider = rawProvider.trim().toLowerCase()
    if (!provider || !entry)
      continue
    const next: ProviderAccountConcurrencyDefaults = {}
    const defaultText = entry.default.trim()
    if (defaultText && isValidOptionalConcurrencyText(defaultText))
      next.default = Number(defaultText)
    const plans: Record<string, number> = {}
    for (const [rawPlan, value] of Object.entries(entry.plans ?? {})) {
      const plan = rawPlan.trim().toLowerCase()
      const text = value.trim()
      if (!plan || !text || !isValidOptionalConcurrencyText(text))
        continue
      plans[plan] = Number(text)
    }
    if (Object.keys(plans).length > 0)
      next.plans = plans
    if (next.default !== undefined || (next.plans && Object.keys(next.plans).length > 0))
      result[provider] = next
  }
  return result
}

export function validateConcurrencyRulesDraft(draft: AccountConcurrencyRulesDraft): boolean {
  for (const entry of Object.values(draft)) {
    if (!isValidOptionalConcurrencyText(entry.default))
      return false
    for (const [plan, value] of Object.entries(entry.plans ?? {})) {
      if (value.trim() && !isValidPlanKey(plan))
        return false
      if (!isValidOptionalConcurrencyText(value))
        return false
    }
  }
  return true
}

export function countProviderConcurrencyOverrides(entry?: ProviderConcurrencyDraft): number {
  if (!entry)
    return 0
  let count = entry.default.trim()
    ? 1
    : 0
  for (const value of Object.values(entry.plans ?? {})) {
    if (value.trim())
      count += 1
  }
  return count
}
