<?php
declare(strict_types=1);

/**
 * Return the first $count Fibonacci numbers, starting with 0, 1.
 *
 * Iterative, so it runs in O($count) time and O($count) memory.
 *
 * @param int $count Number of terms to generate (must be >= 0).
 * @return list<int>
 */
function fibonacci(int $count): array
{
    if ($count < 0) {
        throw new InvalidArgumentException('count must be >= 0');
    }

    $sequence = [];
    $previous = 0;
    $current = 1;

    for ($i = 0; $i < $count; $i++) {
        $sequence[] = $previous;
        [$previous, $current] = [$current, $previous + $current];
    }

    return $sequence;
}

if (PHP_SAPI === 'cli' && realpath(__FILE__) === realpath($_SERVER['SCRIPT_FILENAME'] ?? '')) {
    $count = $argv[1] ?? '10';

    if (!ctype_digit((string) $count)) {
        fwrite(STDERR, "Usage: php fibonacci.php [count]\n");
        exit(1);
    }

    $terms = fibonacci((int) $count);

    if ($terms === []) {
        echo "(no terms)\n";
    } else {
        echo implode(', ', $terms) . "\n";
    }
}
