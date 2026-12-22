<script setup lang="ts">
import type { FleetTeamMother, FleetTeamTeam } from '@/api'

import { ZPopover } from '@codex-proxy/ui'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import { fleetTeamOwnerEmails } from '../utils/teams'

const props = defineProps<{
  team: FleetTeamTeam
  mother?: FleetTeamMother | null
}>()
const { t } = useI18n({ useScope: 'global' })
const emails = computed(() => fleetTeamOwnerEmails(props.team, props.mother))

function role(index: number) {
  return index === 0 && props.team.rotationMode !== 'rotating'
    ? t('fleetTeams.detail.fixedPrimary')
    : t('fleetTeams.roles.owner')
}
</script>

<template>
  <ZPopover v-if="emails.length" :trigger="['hover', 'click']" placement="top">
    <template #reference="{ open }">
      <button type="button" class="grid w-full min-w-0 cursor-pointer gap-0.5 border-0 bg-transparent p-0 text-left" :aria-expanded="open" @click.stop>
        <span v-for="(email, index) in emails.slice(0, 2)" :key="email" class="flex min-w-0 items-center gap-1.5">
          <span class="shrink-0 text-z-xs text-z-text-tertiary">{{ role(index) }}</span>
          <span class="truncate text-z-sm text-z-text-secondary">{{ email }}</span>
          <span v-if="index === 1 && emails.length > 2" class="shrink-0 text-z-xs text-z-link">+{{ emails.length - 2 }}</span>
        </span>
      </button>
    </template>
    <div class="grid max-w-96 gap-1 text-z-sm">
      <div v-for="(email, index) in emails" :key="email" class="flex gap-2">
        <span class="shrink-0 text-z-text-tertiary">{{ role(index) }}</span>
        <span class="select-text wrap-anywhere">{{ email }}</span>
      </div>
    </div>
  </ZPopover>
  <span v-else>—</span>
</template>
