<script setup lang="ts">
import type { FleetTeamTeam } from '@/api'

import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import { fleetTeamSeatNumbers } from '../utils/teams'

const props = defineProps<{
  team: FleetTeamTeam
}>()

const { t } = useI18n({ useScope: 'global' })
const seats = computed(() => fleetTeamSeatNumbers(props.team))
const percent = computed(() => {
  const { used, entitled } = seats.value
  if (used === null || entitled === null || entitled <= 0)
    return null
  return Math.min(100, Math.max(0, used / entitled * 100))
})
</script>

<template>
  <div class="grid min-w-24 gap-1.5">
    <div class="flex items-baseline gap-1 tabular-nums">
      <strong class="text-z-text">
        {{ seats.used ?? '—' }}
      </strong>
      <span class="text-z-text-quaternary">
        / {{ seats.entitled ?? '—' }}
      </span>
    </div>
    <div
      v-if="percent !== null"
      class="h-1.5 overflow-hidden rounded-full bg-z-fill-tertiary"
    >
      <span
        class="block h-full rounded-full bg-z-primary transition-[width]"
        :style="{ width: `${percent}%` }"
      />
    </div>
    <span v-if="seats.reserved" class="text-z-xs text-z-warning">
      {{ t('fleetTeams.seats.reserved', { count: seats.reserved }) }}
    </span>
  </div>
</template>
