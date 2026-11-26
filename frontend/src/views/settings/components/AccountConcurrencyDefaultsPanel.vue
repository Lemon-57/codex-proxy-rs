<script setup lang="ts">
import type { AccountConcurrencyRulesDraft } from '../utils/concurrencyRules'
import type { BuiltinProvider } from '@/providers/catalog'
import { ZButton, ZFormItem, ZIconButton, ZInput } from '@codex-proxy/ui'
import { Plus, RotateCcw, X } from '@lucide/vue'
import { computed, shallowRef } from 'vue'
import { useI18n } from 'vue-i18n'
import { formatProviderLabel, PROVIDER_IDS, providerIcon } from '@/providers/catalog'
import {
  countProviderConcurrencyOverrides,
  isValidOptionalConcurrencyText,
  isValidPlanKey,
  PROVIDER_PLAN_PRESETS,
} from '../utils/concurrencyRules'

const props = defineProps<{
  globalDefault: string
  disabled?: boolean
}>()

const rules = defineModel<AccountConcurrencyRulesDraft>({ required: true })
const { t } = useI18n({ useScope: 'global' })

const activeProvider = shallowRef<BuiltinProvider>(PROVIDER_IDS[0]!)
const customPlanKey = shallowRef('')
const customPlanValue = shallowRef('')

function ensureProviderEntry(provider: BuiltinProvider) {
  if (!rules.value[provider]) {
    rules.value[provider] = { default: '', plans: {} }
  }
  return rules.value[provider]!
}

const activeEntry = computed(() => ensureProviderEntry(activeProvider.value))
const presetPlans = computed(() => PROVIDER_PLAN_PRESETS[activeProvider.value])
const presetKeys = computed(() => new Set(presetPlans.value.map(item => item.key)))

const customPlanKeys = computed(() =>
  Object.keys(activeEntry.value.plans)
    .filter(key => !presetKeys.value.has(key))
    .sort(),
)

const activeOverrideCount = computed(() => countProviderConcurrencyOverrides(activeEntry.value))

function formatLimitDisplay(raw: string): string | null {
  const trimmed = raw.trim()
  if (!trimmed || !isValidOptionalConcurrencyText(trimmed))
    return null
  return trimmed === '0'
    ? t('common.values.unlimited')
    : trimmed
}

const providerDefaultPlaceholder = computed(() => {
  const globalDisplay = formatLimitDisplay(props.globalDefault)
  return globalDisplay
    ? t('settings.concurrency.rules.inheritGlobalValue', { value: globalDisplay })
    : t('settings.concurrency.rules.inheritGlobal')
})

const planPlaceholder = computed(() => {
  const providerDisplay = formatLimitDisplay(activeEntry.value.default)
  if (providerDisplay)
    return t('settings.concurrency.rules.inheritProviderValue', { value: providerDisplay })
  return providerDefaultPlaceholder.value
})

const providerDefaultModel = computed({
  get: () => activeEntry.value.default,
  set: (value: string) => {
    ensureProviderEntry(activeProvider.value).default = value
  },
})

function getPlanValue(planKey: string): string {
  return activeEntry.value.plans[planKey] ?? ''
}

function setPlanValue(planKey: string, value: string) {
  const entry = ensureProviderEntry(activeProvider.value)
  if (!value.trim() && presetKeys.value.has(planKey)) {
    delete entry.plans[planKey]
    return
  }
  entry.plans[planKey] = value
}

function removeCustomPlan(planKey: string) {
  const entry = ensureProviderEntry(activeProvider.value)
  delete entry.plans[planKey]
}

function clearActiveProvider() {
  rules.value[activeProvider.value] = { default: '', plans: {} }
}

const canAddCustomPlan = computed(() => {
  const key = customPlanKey.value.trim().toLowerCase()
  return isValidPlanKey(key)
    && !presetKeys.value.has(key)
    && !(key in activeEntry.value.plans)
    && Boolean(customPlanValue.value.trim())
    && isValidOptionalConcurrencyText(customPlanValue.value)
})

function addCustomPlan() {
  const key = customPlanKey.value.trim().toLowerCase()
  const value = customPlanValue.value.trim()
  if (!canAddCustomPlan.value)
    return
  ensureProviderEntry(activeProvider.value).plans[key] = value
  customPlanKey.value = ''
  customPlanValue.value = ''
}
</script>

<template>
  <div class="mt-5 border-t border-z-border-secondary pt-5">
    <div class="flex flex-wrap items-start justify-between gap-3">
      <div class="min-w-0">
        <p class="m-0 text-z font-emphasis text-z-text">
          {{ t('settings.concurrency.rules.title') }}
        </p>
        <p class="m-0 mt-1 text-z-sm text-z-text-secondary">
          {{ t('settings.concurrency.rules.description') }}
        </p>
      </div>

      <div
        role="tablist"
        :aria-label="t('settings.concurrency.rules.providerTabs')"
        class="inline-flex flex-wrap items-center gap-1 rounded-z bg-z-fill-quaternary p-1 shadow-z-tertiary"
      >
        <button
          v-for="providerId in PROVIDER_IDS"
          :key="providerId"
          type="button"
          role="tab"
          :aria-selected="activeProvider === providerId"
          :disabled="disabled"
          class="inline-flex h-8 cursor-pointer items-center gap-1.5 rounded-z-sm border-0 px-3 text-z-sm font-emphasis transition-[background-color,color,box-shadow] duration-150 outline-none focus-visible:ring-2 focus-visible:ring-z-control-outline"
          :class="activeProvider === providerId
            ? 'bg-z-bg-container text-z-primary-text shadow-z-tertiary'
            : 'bg-transparent text-z-text-secondary hover:text-z-text'"
          @click="activeProvider = providerId"
        >
          <component :is="providerIcon(providerId)" class="size-4 shrink-0" aria-hidden="true" />
          <span>{{ formatProviderLabel(providerId) }}</span>
          <span
            v-if="countProviderConcurrencyOverrides(rules[providerId]) > 0"
            class="inline-flex h-4.5 min-w-4.5 items-center justify-center rounded-full bg-z-primary/15 px-1 text-[11px] font-bold text-z-primary-text tabular-nums"
          >
            {{ countProviderConcurrencyOverrides(rules[providerId]) }}
          </span>
        </button>
      </div>
    </div>

    <ZFormItem
      prop="defaultConcurrencyRules"
      class="mt-4"
    >
      <div class="w-full rounded-z bg-z-fill-quaternary px-4 py-4">
        <div class="flex flex-wrap items-end justify-between gap-4 border-b border-z-border-secondary pb-4">
          <div class="w-full min-w-0 @md:max-w-xs">
            <div class="mb-1.5 flex items-center gap-1.5 text-z-sm font-emphasis text-z-text">
              <component :is="providerIcon(activeProvider)" class="size-3.5 shrink-0 text-z-text-secondary" aria-hidden="true" />
              <span>{{ t('settings.concurrency.rules.providerDefault', { provider: formatProviderLabel(activeProvider) }) }}</span>
            </div>
            <ZInput
              v-model="providerDefaultModel"
              :aria-label="t('settings.concurrency.rules.providerDefault', { provider: formatProviderLabel(activeProvider) })"
              type="number"
              min="0"
              max="4294967295"
              step="1"
              :placeholder="providerDefaultPlaceholder"
              :disabled="disabled"
            />
            <p
              v-if="!isValidOptionalConcurrencyText(providerDefaultModel)"
              class="m-0 mt-1 text-z-xs text-z-danger-text"
            >
              {{ t('settings.form.invalidConcurrencyRules') }}
            </p>
            <p v-else class="m-0 mt-1 text-z-xs text-z-text-tertiary">
              {{ t('settings.concurrency.rules.providerDefaultHelp') }}
            </p>
          </div>

          <ZButton
            v-if="activeOverrideCount > 0"
            size="small"
            :disabled="disabled"
            @click="clearActiveProvider"
          >
            <template #icon>
              <RotateCcw class="size-3.5" />
            </template>
            {{ t('settings.concurrency.rules.clearProvider') }}
          </ZButton>
        </div>

        <div class="mt-4">
          <p class="m-0 mb-3 text-z-sm font-emphasis text-z-text-secondary">
            {{ t('settings.concurrency.rules.planOverridesTitle', { provider: formatProviderLabel(activeProvider) }) }}
          </p>
          <div class="grid min-w-0 gap-3 @sm:grid-cols-2 @2xl:grid-cols-3 @5xl:grid-cols-4">
            <div
              v-for="plan in presetPlans"
              :key="plan.key"
              class="min-w-0"
            >
              <div
                class="mb-1 flex items-center justify-between gap-2 text-z-xs font-emphasis text-z-text-secondary"
                :title="plan.key"
              >
                <span class="truncate text-z-text">{{ plan.label }}</span>
                <span class="shrink-0 font-mono text-[11px] text-z-text-tertiary">{{ plan.key }}</span>
              </div>
              <ZInput
                :model-value="getPlanValue(plan.key)"
                :aria-label="`${formatProviderLabel(activeProvider)} ${plan.label}`"
                type="number"
                min="0"
                max="4294967295"
                step="1"
                :placeholder="planPlaceholder"
                :disabled="disabled"
                @update:model-value="setPlanValue(plan.key, $event)"
              />
              <p
                v-if="!isValidOptionalConcurrencyText(getPlanValue(plan.key))"
                class="m-0 mt-1 text-z-xs text-z-danger-text"
              >
                {{ t('settings.form.invalidConcurrencyRules') }}
              </p>
            </div>

            <div
              v-for="planKey in customPlanKeys"
              :key="planKey"
              class="min-w-0"
            >
              <div class="mb-1 flex items-center justify-between gap-1 text-z-xs font-emphasis text-z-text-secondary">
                <span class="truncate font-mono text-z-text" :title="planKey">{{ planKey }}</span>
                <ZIconButton
                  size="small"
                  class="size-5! p-0"
                  :aria-label="t('settings.concurrency.rules.removePlan')"
                  :disabled="disabled"
                  @click="removeCustomPlan(planKey)"
                >
                  <X class="size-3" />
                </ZIconButton>
              </div>
              <ZInput
                :model-value="getPlanValue(planKey)"
                :aria-label="`${formatProviderLabel(activeProvider)} ${planKey}`"
                type="number"
                min="0"
                max="4294967295"
                step="1"
                :placeholder="planPlaceholder"
                :disabled="disabled"
                @update:model-value="setPlanValue(planKey, $event)"
              />
              <p
                v-if="!isValidOptionalConcurrencyText(getPlanValue(planKey))"
                class="m-0 mt-1 text-z-xs text-z-danger-text"
              >
                {{ t('settings.form.invalidConcurrencyRules') }}
              </p>
            </div>
          </div>

          <div class="mt-4 flex flex-wrap items-center gap-2 border-t border-z-border-secondary/60 pt-3.5">
            <ZInput
              v-model="customPlanKey"
              class="w-full @sm:w-52"
              :aria-label="t('settings.concurrency.rules.customPlanKeyPlaceholder')"
              :placeholder="t('settings.concurrency.rules.customPlanKeyPlaceholder')"
              :disabled="disabled"
              autocomplete="off"
            />
            <ZInput
              v-model="customPlanValue"
              class="w-full @sm:w-36"
              :aria-label="t('settings.concurrency.rules.customPlanLimitPlaceholder')"
              type="number"
              min="0"
              max="4294967295"
              step="1"
              :placeholder="t('settings.concurrency.rules.customPlanLimitPlaceholder')"
              :disabled="disabled"
            />
            <ZButton
              size="small"
              :disabled="disabled || !canAddCustomPlan"
              @click="addCustomPlan"
            >
              <template #icon>
                <Plus class="size-3.5" />
              </template>
              {{ t('settings.concurrency.rules.addCustomPlan') }}
            </ZButton>
          </div>
        </div>
      </div>
    </ZFormItem>
  </div>
</template>
