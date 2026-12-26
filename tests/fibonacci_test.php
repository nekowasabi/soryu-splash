<?php
declare(strict_types=1);

require __DIR__ . '/../examples/fibonacci.php';

$failures = 0;
$checks = 0;

function check(bool $condition, string $label): void
{
    global $failures, $checks;
    $checks++;
    if ($condition) {
        echo "PASS: {$label}\n";
    } else {
        $failures++;
        echo "FAIL: {$label}\n";
    }
}

function runCli(array $args): array
{
    $script = __DIR__ . '/../examples/fibonacci.php';
    $php = PHP_BINARY !== '' ? PHP_BINARY : 'php';
    $command = escapeshellcmd($php) . ' ' . escapeshellarg($script);
    foreach ($args as $arg) {
        $command .= ' ' . escapeshellarg($arg);
    }

    $process = proc_open($command, [
        0 => ['pipe', 'r'],
        1 => ['pipe', 'w'],
        2 => ['pipe', 'w'],
    ], $pipes);
    if ($process === false) {
        return ['', '', -1];
    }
    fclose($pipes[0]);
    $stdout = stream_get_contents($pipes[1]);
    $stderr = stream_get_contents($pipes[2]);
    fclose($pipes[1]);
    fclose($pipes[2]);
    $exitCode = proc_close($process);

    return [$stdout === false ? '' : $stdout, $stderr === false ? '' : $stderr, $exitCode];
}

// Function behavior: observable output, not internals.
check(fibonacci(0) === [], 'count 0 returns empty array');
check(fibonacci(1) === [0], 'count 1 returns [0]');
check(fibonacci(2) === [0, 1], 'count 2 returns [0, 1]');
check(fibonacci(3) === [0, 1, 1], 'count 3 returns [0, 1, 1]');
check(
    fibonacci(10) === [0, 1, 1, 2, 3, 5, 8, 13, 21, 34],
    'count 10 returns the first ten Fibonacci numbers'
);
check(
    fibonacci(20) === [0, 1, 1, 2, 3, 5, 8, 13, 21, 34, 55, 89, 144, 233, 377, 610, 987, 1597, 2584, 4181],
    'count 20 returns the first twenty Fibonacci numbers'
);

try {
    fibonacci(-1);
    check(false, 'negative count throws InvalidArgumentException');
} catch (InvalidArgumentException) {
    check(true, 'negative count throws InvalidArgumentException');
}

// CLI behavior.
[$stdout, $stderr, $exitCode] = runCli([]);
check($exitCode === 0 && $stdout === "0, 1, 1, 2, 3, 5, 8, 13, 21, 34\n", 'CLI default prints ten terms');
check($stderr === '', 'CLI default writes nothing to stderr');

[$stdout, $stderr, $exitCode] = runCli(['5']);
check($exitCode === 0 && $stdout === "0, 1, 1, 2, 3\n", 'CLI 5 prints five terms');

[$stdout, $stderr, $exitCode] = runCli(['0']);
check($exitCode === 0 && $stdout === "(no terms)\n", 'CLI 0 prints (no terms)');

[$stdout, $stderr, $exitCode] = runCli(['abc']);
check($exitCode === 1 && str_contains($stderr, 'Usage:'), 'CLI invalid argument exits 1 with usage on stderr');

echo "\n{$checks} checks, {$failures} failures\n";
exit($failures === 0 ? 0 : 1);
