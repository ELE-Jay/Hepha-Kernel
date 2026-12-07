#include <stdint.h>

/* Fixed two-layer, integer classifier over deterministic 16-element inputs. */
uint32_t classify(uint32_t seed)
{
    int32_t feature[16];
    int32_t hidden[8];
    for (int i = 0; i < 16; ++i) {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        feature[i] = (int32_t)(seed & 127u) - 64;
    }
    for (int h = 0; h < 8; ++h) {
        int32_t sum = h * 3 - 7;
        for (int i = 0; i < 16; ++i) {
            int32_t weight = ((h * 13 + i * 7 + h * i * 3) % 17) - 8;
            sum += feature[i] * weight;
        }
        hidden[h] = sum > 0 ? sum : 0;
    }
    int32_t score = 11;
    for (int h = 0; h < 8; ++h)
        score += hidden[h] * ((h * 9 + 2) % 13 - 6);
    return score < 0 ? (0x80000000u | (uint32_t)(-score)) : (uint32_t)score;
}

/* The second stage evaluates a fixed set of transformed inputs. */
uint32_t refine(uint32_t seed)
{
    uint32_t result = 0;
    for (uint32_t i = 1; i <= 64; ++i)
        result = (result ^ classify(seed ^ (i * 0x9e3779b9u))) * 16777619u;
    return result;
}
