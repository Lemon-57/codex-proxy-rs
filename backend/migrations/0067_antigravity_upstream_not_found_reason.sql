set local lock_timeout = '5ms';
set local statement_timeout = '500ms';

alter table provider_accounts
    drop constraint provider_accounts_error_reason_ck,
    add constraint provider_accounts_error_reason_ck check (
        last_error_reason is null or last_error_reason in (
            'account_unverified', 'access_token_expired', 'credential_expired',
            'credential_invalid', 'account_banned', 'upstream_not_found'
        )
    ) not valid;

alter table provider_accounts validate constraint provider_accounts_error_reason_ck;
