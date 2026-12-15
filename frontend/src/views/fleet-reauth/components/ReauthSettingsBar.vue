<script setup lang="ts">
import type { SelectOption } from '@codex-proxy/ui'
import type { FleetReauthExecutorStatus } from '@/api'
import { ZSelect, ZSwitch, ZTag } from '@codex-proxy/ui'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import HelpPopover from '@/components/HelpPopover.vue'
import { displayTime } from '../utils/format'

const props = defineProps<{
  automationEnabled: boolean
  automationLoaded: boolean
  automationBusy: boolean
  concurrencyBusy: boolean
  concurrencyOptions: SelectOption<string>[]
  concurrencySelection: string
  executorError: boolean
  executorLoaded: boolean
  executorStatus: FleetReauthExecutorStatus | null
}>()

const emit = defineEmits<{
  automationChange: [enabled: boolean]
  concurrencyChange: [value: string]
}>()

const { t } = useI18n({ useScope: 'global' })

const automationLabel = computed(() => props.automationLoaded
  ? t('fleetReauth.settings.automation')
  : t('fleetReauth.settings.automationLoading'))

const executorLabel = computed(() => {
  if (!props.executorLoaded)
    return t('fleetReauth.settings.executorLoading')
  if (props.executorError)
    return t('fleetReauth.settings.executorUnavailable')
  const status = props.executorStatus
  if (!status)
    return t('fleetReauth.settings.executorUnavailable')
  if (status.standby)
    return t('fleetReauth.settings.executorStandby')
  if (status.localOwner)
    return t('fleetReauth.settings.executorLocalOwner')
  if (status.expiresAt && status.expiresAt > Date.now())
    return t('fleetReauth.settings.executorOtherOwner')
  return t('fleetReauth.settings.executorIdle')
})

const executorTone = computed(() => {
  if (!props.executorLoaded || props.executorError || !props.executorStatus)
    return 'default'
  if (props.executorStatus.standby)
    return 'default'
  if (props.executorStatus.localOwner)
    return 'success'
  if (props.executorStatus.expiresAt && props.executorStatus.expiresAt > Date.now())
    return 'info'
  return 'warning'
})

const executorExpiry = computed(() => {
  const expiresAt = props.executorStatus?.expiresAt
  if (!expiresAt || expiresAt <= 0)
    return ''
  return t('fleetReauth.settings.executorExpiresAt', {
    time: displayTime(expiresAt),
  })
})

function onConcurrencyChange(value: string | undefined) {
  if (value)
    emit('concurrencyChange', value)
}
</script>

<template>
  <div
    class="flex min-w-0 flex-wrap items-center justify-end gap-x-4 gap-y-2"
    role="group"
    :aria-label="t('fleetReauth.settings.title')"
  >
    <div class="flex items-center gap-1">
      <ZSwitch
        :model-value="automationEnabled"
        :label="automationLabel"
        :disabled="!automationLoaded || automationBusy"
        @update:model-value="emit('automationChange', $event)"
      />
      <HelpPopover :label="t('fleetReauth.settings.helpLabel')" wide>
        <ul class="m-0 grid list-disc gap-1.5 pl-4">
          <li>{{ t('fleetReauth.settings.help.method') }}</li>
          <li>{{ t('fleetReauth.settings.help.automation') }}</li>
          <li>{{ t('fleetReauth.settings.help.concurrency') }}</li>
          <li>{{ t('fleetReauth.settings.help.policy') }}</li>
          <li>{{ t('fleetReauth.settings.help.logout') }}</li>
        </ul>
      </HelpPopover>
    </div>

    <ZSelect
      :model-value="concurrencySelection"
      :options="concurrencyOptions"
      :disabled="concurrencyBusy"
      :aria-label="t('fleetReauth.settings.concurrencyAria')"
      class="w-28"
      @update:model-value="onConcurrencyChange"
    />

    <div class="flex items-center gap-2 text-z-sm text-z-text-secondary">
      <span>{{ t('fleetReauth.settings.executorTitle') }}</span>
      <ZTag :type="executorTone" size="small" round>
        {{ executorLabel }}
      </ZTag>
      <span v-if="executorExpiry" class="text-z-xs text-z-text-tertiary">{{ executorExpiry }}</span>
    </div>
  </div>
</template>
