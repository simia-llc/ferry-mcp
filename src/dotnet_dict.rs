//! A string-keyed map that enumerates in the order .NET's ConcurrentDictionary&lt;string, V&gt;(StringComparer.Ordinal)
//! does, so lists built from one (connected environments, remembered credential values) come out as in 1.0.1.
//!
//! .NET 8 and later hash such keys with string.GetNonRandomizedHashCode. The table starts with
//! GetPrime(max(31, processors)) buckets and one lock per processor; each lock may guard buckets.Length / locks
//! entries. Past that budget the table either doubles the budget (while under a quarter full) or grows to
//! GetPrime(2 x length) buckets and doubles the locks. A new entry goes to the head of its bucket; enumeration walks
//! the buckets in order. Checked against ferry-mcp 1.0.1 with 564 connects, removals and updates at 48 and at 8
//! processors (parity/order.json).

pub struct OrdinalDict<V> {
    buckets: Vec<Vec<(String, V)>>,
    count_per_lock: Vec<usize>,
    budget: usize,
}

impl<V: Clone> OrdinalDict<V> {
    pub fn new() -> Self {
        Self::with_processors(processor_count())
    }

    pub fn with_processors(processors: usize) -> Self {
        let locks = processors.max(1);
        let capacity = get_prime(locks.max(31));
        OrdinalDict { buckets: vec![Vec::new(); capacity], count_per_lock: vec![0; locks], budget: capacity / locks }
    }

    fn slot(&self, key: &str) -> (usize, usize) {
        let bucket = (non_randomized_hash(key) as usize) % self.buckets.len();
        (bucket, bucket % self.count_per_lock.len())
    }

    pub fn get(&self, key: &str) -> Option<&V> {
        let (bucket, _) = self.slot(key);
        self.buckets[bucket].iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    /// Adds or replaces. A replaced entry keeps its place.
    pub fn insert(&mut self, key: &str, value: V) {
        let (bucket, lock) = self.slot(key);
        if let Some(entry) = self.buckets[bucket].iter_mut().find(|(k, _)| k == key) {
            entry.1 = value;
            return;
        }
        self.buckets[bucket].insert(0, (key.to_string(), value));
        self.count_per_lock[lock] += 1;
        if self.count_per_lock[lock] > self.budget {
            self.grow();
        }
    }

    pub fn remove(&mut self, key: &str) -> bool {
        let (bucket, lock) = self.slot(key);
        match self.buckets[bucket].iter().position(|(k, _)| k == key) {
            Some(at) => {
                self.buckets[bucket].remove(at);
                self.count_per_lock[lock] -= 1;
                true
            }
            None => false,
        }
    }

    fn grow(&mut self) {
        let count: usize = self.count_per_lock.iter().sum();
        if count < self.buckets.len() / 4 {
            self.budget = self.budget.saturating_mul(2);
            return;
        }
        let length = get_prime(self.buckets.len() * 2);
        let mut locks = self.count_per_lock.len();
        if locks < 1024 {
            locks *= 2;
        }
        let mut buckets: Vec<Vec<(String, V)>> = vec![Vec::new(); length];
        let mut counts = vec![0usize; locks];
        for old in std::mem::take(&mut self.buckets) {
            for (key, value) in old {
                let bucket = (non_randomized_hash(&key) as usize) % length;
                buckets[bucket].insert(0, (key, value));
                counts[bucket % locks] += 1;
            }
        }
        self.buckets = buckets;
        self.count_per_lock = counts;
        self.budget = (length / locks).max(1);
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &V)> {
        self.buckets.iter().flat_map(|bucket| bucket.iter().map(|(k, v)| (k, v)))
    }

    pub fn keys(&self) -> Vec<String> {
        self.iter().map(|(k, _)| k.clone()).collect()
    }
}

impl<V: Clone> Default for OrdinalDict<V> {
    fn default() -> Self {
        Self::new()
    }
}

/// Environment.ProcessorCount: DOTNET_PROCESSOR_COUNT when it is a positive number, else the processors this
/// process may use.
pub fn processor_count() -> usize {
    if let Ok(text) = std::env::var("DOTNET_PROCESSOR_COUNT")
        && let Ok(value) = text.trim().parse::<usize>()
        && value > 0
    {
        return value;
    }
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1)
}

/// string.GetNonRandomizedHashCode: reads the UTF-16 text two code units at a time, including the terminating zero.
pub fn non_randomized_hash(text: &str) -> u32 {
    let mut units: Vec<u16> = text.encode_utf16().collect();
    let mut length = units.len() as isize;
    units.extend([0u16; 4]);
    let pair = |i: usize| units[i] as u32 | (units[i + 1] as u32) << 16;
    let mut hash1: u32 = (5381u32 << 16).wrapping_add(5381);
    let mut hash2 = hash1;
    let mut i = 0usize;
    while length > 2 {
        length -= 4;
        hash1 = hash1.rotate_left(5).wrapping_add(hash1) ^ pair(i);
        hash2 = hash2.rotate_left(5).wrapping_add(hash2) ^ pair(i + 2);
        i += 4;
    }
    if length > 0 {
        hash2 = hash2.rotate_left(5).wrapping_add(hash2) ^ pair(i);
    }
    hash1.wrapping_add(hash2.wrapping_mul(1566083941))
}

const PRIMES: [usize; 72] = [
    3, 7, 11, 17, 23, 29, 37, 47, 59, 71, 89, 107, 131, 163, 197, 239, 293, 353, 431, 521, 631, 761, 919, 1103, 1327, 1597, 1931,
    2333, 2801, 3371, 4049, 4861, 5839, 7013, 8419, 10103, 12143, 14591, 17519, 21023, 25229, 30293, 36353, 43627, 52361, 62851,
    75431, 90523, 108631, 130363, 156437, 187751, 225307, 270371, 324449, 389357, 467237, 560689, 672827, 807403, 968897, 1162687,
    1395263, 1674319, 2009191, 2411033, 2893249, 3471899, 4166287, 4999559, 5999471, 7199369,
];

/// HashHelpers.GetPrime.
fn get_prime(min: usize) -> usize {
    if let Some(prime) = PRIMES.iter().find(|p| **p >= min) {
        return *prime;
    }
    let mut i = min | 1;
    while !(is_prime(i) && (i - 1) % 101 != 0) {
        i += 2;
    }
    i
}

fn is_prime(n: usize) -> bool {
    if n & 1 == 0 {
        return n == 2;
    }
    let mut divisor = 3;
    while divisor * divisor <= n {
        if n % divisor == 0 {
            return false;
        }
        divisor += 2;
    }
    true
}
