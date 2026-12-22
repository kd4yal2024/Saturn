/* No device access. Exercise the production speaker decisions. */
#include "../InSpkrAudio.c"
#include <assert.h>

static void TestRefill(void)
{
    bool Prefill = false;
    assert(GetSpeakerWriteFrames(0, &Prefill, 0, 10000) == 0);
    assert(GetSpeakerWriteFrames(0, &Prefill, 1, 0) == 1);
    assert(GetSpeakerWriteFrames(0, &Prefill, 1, 686) == 1);
    assert(GetSpeakerWriteFrames(0, &Prefill, 2, 0) == 2);
    assert(GetSpeakerWriteFrames(0, &Prefill, 32, 0) == VSPKMAXDMAWRITEFRAMES);
    assert(Prefill);
    /* A partial frame still represents data in hardware. */
    for(unsigned int Words = 1; Words < VSPKEMERGENCYLOWFRAMES * VMEMWORDSPERFRAME; ++Words)
    {
        assert(GetSpeakerWriteFrames(Words, &Prefill, 1, 749) == 0);
        assert(GetSpeakerWriteFrames(Words, &Prefill, 1, 750) == 1);
        assert(GetSpeakerWriteFrames(Words, &Prefill, 2, 0) == 2);
    }
    assert(GetSpeakerWriteFrames(160, &Prefill, 1, 2999) == 0);
    assert(GetSpeakerWriteFrames(160, &Prefill, 1, 3000) == 1);
    assert(GetSpeakerWriteFrames(512, &Prefill, 3, 0) == 3);
    assert(!Prefill);
    assert(GetSpeakerWriteFrames(512, &Prefill, 2, 2999) == 0);
    assert(GetSpeakerGapSilenceFrames(0, 0) == 0);
    assert(GetSpeakerGapSilenceFrames(0, 12) == VSPKGAPSILENCEMAXWRITEFRAMES);
    puts("speaker empty FIFO, 686 us incident, reserve, age and size limits passed");
}

int main(void)
{
    TestRefill();
    return 0;
}
