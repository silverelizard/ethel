import { Box, Button, Flex, Heading, Link as ChakraLink, VStack } from '@chakra-ui/react'
import { Link, useSearchParams } from 'react-router-dom'
import ErrorAlert from '@/components/shared/ErrorAlert'
import ColorModeToggle from '@/components/shared/ColorModeToggle'
import { LOGIN_URL } from '@/api/auth'

/** The `?error=` codes the backend redirects here with. */
const ERROR_MESSAGES: Record<string, string> = {
  denied: "Your account doesn't have access to Ethel.",
  expired: 'That sign-in attempt expired. Please try again.',
  unavailable: "Couldn't reach authentik. Please try again later.",
  failed: 'Could not sign in. Please try again.',
}

export default function LoginPage() {
  const [params] = useSearchParams()
  const error = params.get('error')
  const errorMessage = error ? (ERROR_MESSAGES[error] ?? ERROR_MESSAGES.failed) : null

  return (
    <Flex minH="100vh" align="center" justify="center" bg="bg.canvas" px={4} position="relative">
      <ColorModeToggle size="sm" position="absolute" top={3} right={4} />
      <Box bg="bg.surface" p={8} borderRadius="lg" boxShadow="md" w="full" maxW="sm">
        <VStack spacing={5} align="stretch">
          <Heading size="lg">Ethel</Heading>
          {errorMessage && <ErrorAlert message={errorMessage} />}
          <Button as="a" href={LOGIN_URL} colorScheme="brand">
            Sign in with authentik
          </Button>
          <ChakraLink as={Link} to="/" textAlign="center" fontSize="sm" color="text.subtle">
            Back to the bottle list
          </ChakraLink>
        </VStack>
      </Box>
    </Flex>
  )
}
