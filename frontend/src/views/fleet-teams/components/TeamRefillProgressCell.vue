<script setup lang="ts">
import type { FleetTeamRotationProgress } from '@/api'

import { ZTag } from '@codex-proxy/ui'
import { LoaderCircle } from '@lucide/vue'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'

const props = defineProps<{
  reason?: string
  progress?: FleetTeamRotationProgress | null
}>()

const { t } = useI18n({ useScope: 'global' })

const state = computed(() => {
  switch (props.progress?.status) {
    case 'running':
      return {
        label: t('fleetTeams.progress.running'),
        type: 'info' as const,
      }
    case 'completed':
      return {
        label: t('fleetTeams.progress.completed'),
        type: 'success' as const,
      }
    case 'partial':
      return {
        label: t('fleetTeams.progress.partial'),
        type: 'warning' as const,
      }
    case 'failed':
      return {
        label: t('fleetTeams.progress.failed'),
        type: 'danger' as const,
      }
    default:
      return {
        label: t('fleetTeams.progress.none'),
        type: 'default' as const,
      }
  }
})
</script>

<template>
  <div class="grid min-w-0 gap-1">
    <div class="flex min-w-0 items-center gap-1.5">
      <LoaderCircle
        v-if="progress?.status === 'running'"
        class="size-3.5 shrink-0 animate-spin text-z-info motion-reduce:animate-none"
        aria-hidden="true"
      />
      <ZTag :type="state.type">
        {{ state.label }}
      </ZTag>
    </div>
    <span
      class="line-clamp-2 wrap-break-word text-z-xs font-emphasis text-z-text-secondary"
      :title="reason || progress?.message || undefined"
    >
      {{ reason || progress?.message || t('fleetTeams.progress.noSummary') }}
    </span>
  </div>
</template>
