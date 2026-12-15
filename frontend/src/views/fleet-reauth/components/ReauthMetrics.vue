<script setup lang="ts">
import type { Component } from 'vue'
import type { FleetReauthMetricKey, FleetReauthMetricView } from '../utils/types'
import { ZButton, ZPopover } from '@codex-proxy/ui'
import { Activity, BadgeCheck, CircleAlert, ListChecks, Power } from '@lucide/vue'
import { useI18n } from 'vue-i18n'

defineProps<{
  metrics: FleetReauthMetricView[]
}>()

const emit = defineEmits<{
  select: [key: FleetReauthMetricKey]
}>()

const { t } = useI18n({ useScope: 'global' })

const icons: Record<FleetReauthMetricKey, Component> = {
  error: CircleAlert,
  queue: Activity,
  batchSuccess: BadgeCheck,
  batchUnfinished: ListChecks,
  readyToEnable: Power,
}

function toneClass(tone: FleetReauthMetricView['tone']) {
  switch (tone) {
    case 'error':
    case 'failed':
      return 'bg-z-error-container text-z-error-on-container'
    case 'queue':
      return 'bg-z-blue-container text-z-blue-on-container'
    case 'success':
      return 'bg-z-green-container text-z-green-on-container'
    case 'enable':
      return 'bg-z-warning-container text-z-warning-on-container'
  }
}
</script>

<template>
  <div
    class="flex min-w-0 flex-wrap items-center gap-2"
    role="group"
    :aria-label="t('fleetReauth.metrics.groupLabel')"
  >
    <ZPopover
      v-for="metric in metrics"
      :key="metric.key"
      trigger="hover"
      placement="top"
      role="tooltip"
      :hover-delay="240"
    >
      <template #reference="{ close }">
        <ZButton
          size="small"
          variant="plain"
          :type="metric.active ? 'primary' : 'default'"
          :aria-pressed="metric.active"
          :aria-label="t('fleetReauth.metrics.showFilterAria', { label: metric.label })"
          @click="close(); emit('select', metric.key)"
        >
          <span
            class="inline-flex size-4.5 shrink-0 items-center justify-center rounded-z-sm"
            :class="toneClass(metric.tone)"
            aria-hidden="true"
          >
            <component :is="icons[metric.key]" class="size-3" />
          </span>
          <span>{{ metric.label }}</span>
          <strong class="font-mono font-heavy tabular-nums">{{ metric.value }}</strong>
        </ZButton>
      </template>
      <div class="px-3 py-2 text-z-xs">
        {{ metric.detail }}
      </div>
    </ZPopover>
  </div>
</template>
