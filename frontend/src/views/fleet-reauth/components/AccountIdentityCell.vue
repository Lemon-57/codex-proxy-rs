<script setup lang="ts">
import type { FleetReauthAccount } from '@/api'
import { ZTag } from '@codex-proxy/ui'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'

const props = defineProps<{
  account: FleetReauthAccount
}>()

const { t } = useI18n({ useScope: 'global' })

const displayName = computed(() => props.account.email || props.account.name)
const initial = computed(() => displayName.value.slice(0, 1).toUpperCase())
</script>

<template>
  <div class="flex min-w-0 items-center justify-start gap-2" :title="displayName">
    <span
      class="grid size-7 shrink-0 place-items-center rounded-z-sm text-z-sm font-heavy"
      :class="account.planType === 'team'
        ? 'bg-z-green-container text-z-green-on-container'
        : 'bg-z-blue-container text-z-blue-on-container'"
      aria-hidden="true"
    >
      {{ initial }}
    </span>
    <span class="min-w-0 truncate text-left text-z font-emphasis text-z-text">{{ displayName }}</span>
    <ZTag
      v-if="!account.proxy"
      type="danger"
      size="small"
      class="shrink-0"
    >
      {{ t('fleetReauth.table.notBoundProxy') }}
    </ZTag>
    <ZTag
      v-else-if="!account.notesValid"
      type="warning"
      size="small"
      class="shrink-0"
    >
      {{ t('fleetReauth.table.notesNeedReview') }}
    </ZTag>
  </div>
</template>
