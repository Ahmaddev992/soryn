# PSScriptAnalyzer settings for the driver validation harness.
# Rules excluded here are deliberate, not oversights:
#
# - PSAvoidUsingWriteHost: this is a CLI harness; console output is the product.
# - PSAvoidUsingInvokeExpression: the executor's entire job is to run the
#   commands built from the in-tree runbook plans (not user input) on the VM.
# - PSUseShouldProcessForStateChangingFunctions: New-SorynStep /
#   New-SorynStagePlan are pure builders — they change no state; the verb is
#   PowerShell convention for factories, not a mutation warning.
# - PSUseSingularNouns: Get-SorynStageNames intentionally returns the full
#   ordered list of stage names.
# - PSUseOutputTypeCorrectly: informational noise on the plan builders.
@{
    ExcludeRules = @(
        'PSAvoidUsingWriteHost',
        'PSAvoidUsingInvokeExpression',
        'PSUseShouldProcessForStateChangingFunctions',
        'PSUseSingularNouns',
        'PSUseOutputTypeCorrectly'
    )
}
